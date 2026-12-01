use std::{
    cell::RefCell,
    collections::HashMap,
    env,
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    hash::{BuildHasher, RandomState},
    io::{self, BufRead, BufReader, Read, Write},
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Path, PathBuf},
    process::{self, Command, Stdio},
    thread,
    time::{Duration, Instant, SystemTime},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    adapter::{Config, Effort},
    adapters::{agy, claude, codex, opencode},
    call_policy::DEFAULT_PROGRESS_CHARS,
    room::{Room, atomic_write, warn_corrupt},
};

const RECENT: usize = 20;
const ID_SPACE: u32 = 32_u32.pow(5);

fn short_id(mut number: u32) -> String {
    let alphabet = b"0123456789abcdefghjkmnpqrstvwxyz";
    let mut id = ['0'; 5];
    for digit in id.iter_mut().rev() {
        *digit = alphabet[(number % 32) as usize] as char;
        number /= 32;
    }
    id.into_iter().collect()
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Running,
    Handoff,
    Done,
    Failed,
    Timeout,
}

impl Status {
    pub fn pending(self) -> bool {
        matches!(self, Self::Running | Self::Handoff)
    }
}

#[derive(Deserialize, Serialize)]
struct Job {
    id: String,
    agent: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    role: Option<String>,
    model: Option<String>,
    effort: Option<Effort>,
    #[serde(skip_serializing_if = "Option::is_none")]
    estimate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    timeout_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    hard_timeout_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    seen_at: Option<DateTime<Utc>>,
    task: String,
    started: DateTime<Utc>,
    finished: Option<DateTime<Utc>>,
    status: Status,
    pid: u32,
    session: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session_at: Option<DateTime<Utc>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    changes: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    violation: Option<String>,
    error: Option<String>,
    #[serde(default)]
    birth: Option<u64>,
    #[serde(default)]
    handoff: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plan: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
}

impl Job {
    fn running(id: String, agent: &str, config: &Config, task: &str, pid: u32) -> Self {
        Self {
            id,
            agent: agent.into(),
            role: config.role.clone(),
            model: config.effective_model(agent),
            effort: config.effort,
            estimate: config.estimate,
            timeout_seconds: Some(config.timeout.as_secs_f64()),
            hard_timeout_seconds: Some(config.hard_timeout.as_secs_f64()),
            seen_at: None,
            task: task.into(),
            started: Utc::now(),
            finished: None,
            status: Status::Running,
            pid,
            session: None,
            session_at: None,
            changes: None,
            violation: None,
            error: None,
            birth: process_birth(pid),
            handoff: false,
            plan: None,
            result: None,
        }
    }
}

pub struct SessionJob {
    pub id: String,
    pub agent: String,
    pub session: String,
}

#[derive(Default)]
pub struct JobPolls(HashMap<String, PollSnapshot>);

#[derive(PartialEq, Eq)]
struct PollSnapshot {
    log: Option<(u64, Option<SystemTime>)>,
    agent: String,
    progress_chars: usize,
}

#[derive(Deserialize)]
pub struct JobSummary {
    pub id: String,
    pub agent: String,
    pub role: Option<String>,
    pub status: Status,
    pub started: DateTime<Utc>,
    pub finished: Option<DateTime<Utc>>,
    pub seen_at: Option<DateTime<Utc>>,
    pub estimate: Option<f64>,
    pub timeout_seconds: Option<f64>,
}

impl JobSummary {
    pub fn elapsed(&self, now: DateTime<Utc>) -> i64 {
        (self.finished.unwrap_or(now) - self.started)
            .num_seconds()
            .max(0)
    }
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
        .filter_map(|entry| {
            let path = entry.path();
            let read = || -> Result<JobSummary> {
                let job: JobSummary = serde_json::from_slice(&fs::read(&path)?)?;
                ensure!(
                    path.file_stem() == Some(OsStr::new(&job.id)),
                    "job record does not match filename"
                );
                Ok(job)
            };
            match read() {
                Ok(job) => Some(job),
                Err(_) => {
                    warn_corrupt(&path, None, "invalid or unreadable job record");
                    None
                }
            }
        })
        .filter_map(|mut job: JobSummary| {
            job.role = job.role.filter(|role| crate::roles::valid_name(role));
            let valid = !job.id.is_empty()
                && job
                    .id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                && !job.agent.is_empty()
                && job.agent.bytes().all(|byte| byte.is_ascii_lowercase());
            if !valid {
                return None;
            }
            if job.status == Status::Handoff
                && let Some(finished) =
                    handoff_finished(&handoff_path(room, &job.id, "result.md"), job.started)
            {
                job.finished = Some(finished);
                job.status = Status::Done;
            }
            Some(job)
        })
        .collect();
    jobs.sort_unstable_by_key(|job| {
        (
            !job.status.pending(),
            std::cmp::Reverse(if job.status.pending() {
                job.started
            } else {
                job.finished.unwrap_or(job.started)
            }),
        )
    });
    jobs
}

pub struct Jobs(PathBuf);

impl Jobs {
    pub fn new(room: &Room) -> Self {
        Self(room.path().join("jobs"))
    }

    fn lock(&self) -> Result<File> {
        fs::create_dir_all(&self.0)?;
        let lock = File::open(&self.0)?;
        lock.lock()?;
        Ok(lock)
    }

    fn path(&self, id: &str, extension: &str) -> Result<PathBuf> {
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

    fn read(&self, id: &str) -> Result<Job> {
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

    fn save(&self, job: &Job) -> Result<()> {
        atomic_write(
            &self.path(&job.id, "json")?,
            &serde_json::to_vec_pretty(job)?,
        )
    }

    fn ids(&self) -> Result<Vec<String>> {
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

    fn scanned(&self, id: &str) -> Option<Job> {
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

    fn resolve(&self, prefix: &str) -> Result<String> {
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

    fn reserve_id(&self, start: u32) -> Result<(String, File)> {
        for offset in 0..ID_SPACE {
            let id = short_id((start + offset) % ID_SPACE);
            if self.path(&id, "json")?.try_exists()? {
                continue;
            }
            match OpenOptions::new()
                .append(true)
                .create_new(true)
                .open(self.path(&id, "log")?)
            {
                Ok(log) => return Ok((id, log)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error.into()),
            }
        }
        bail!("no available job IDs")
    }

    pub fn gemini_handoff(&self, room: &Room, task: &str) -> Result<String> {
        ensure!(!task.trim().is_empty(), "handoff task must not be empty");
        let _lock = self.lock()?;
        let started = Utc::now();
        let seed = RandomState::new().hash_one(started) as u32 % ID_SPACE;
        let (id, _log) = self.reserve_id(seed)?;
        let path = handoff_path(room.path(), &id, "md");
        let result = handoff_path(room.path(), &id, "result.md");
        fs::create_dir_all(path.parent().context("missing handoff directory")?)?;
        let instruction = format!("Do the task in {}.", serde_json::to_string(&path)?);
        atomic_write(
            &path,
            format!(
                "# Gemini handoff {id}\n\nWrite the result to `{}`.\n\n## Task\n\n{task}\n",
                result.display()
            )
            .as_bytes(),
        )?;
        self.save(&Job {
            id,
            agent: "agy".into(),
            role: None,
            model: None,
            effort: None,
            estimate: None,
            timeout_seconds: None,
            hard_timeout_seconds: None,
            seen_at: None,
            task: task.into(),
            started,
            finished: None,
            status: Status::Handoff,
            pid: 0,
            session: None,
            session_at: None,
            changes: None,
            violation: None,
            error: None,
            birth: None,
            handoff: true,
            plan: None,
            result: None,
        })?;
        Ok(instruction)
    }

    pub fn start(
        &self,
        room: &Room,
        agent: &str,
        config: &Config,
        task: &str,
        plan: Value,
    ) -> Result<Value> {
        let current = env::current_exe().ok();
        let runner = runner_path(current.as_deref(), env::var_os("PATH"))
            .context("cannot find an executable roomia job runner")?;
        let _lock = self.lock()?;
        let (id, log) = self.reserve_id(job_seed())?;
        let mut command = Command::new(runner);
        command
            .arg("--room")
            .arg(room.path())
            .args(["job-run", &id])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        detach(&mut command)?;
        let mut child = command.spawn().context("could not start job runner")?;
        let mut job = Job::running(id, agent, config, task, child.id());
        job.plan = Some(plan);
        let result = self.save(&job);
        if result.is_err() {
            let _ = child.kill();
        }
        thread::spawn(move || {
            let _ = child.wait();
        });
        result?;
        Ok(
            json!({"id": job.id, "status": job.status, "agent": job.agent, "role": job.role, "model": job.model, "effort": job.effort, "estimate": job.estimate}),
        )
    }

    pub fn run(&self, id: &str, execute: impl FnOnce(&str, Value) -> Result<Value>) -> Result<()> {
        install_cancel_handler()?;
        let (task, plan) = {
            let _lock = self.lock()?;
            let job = self.read(id)?;
            if job.status != Status::Running {
                return Ok(());
            }
            ensure!(
                job.pid == process::id() && job.birth == process_birth(job.pid),
                "job belongs to another process"
            );
            (job.task, job.plan.context("missing job plan")?)
        };
        let log = OpenOptions::new()
            .append(true)
            .open(self.path(id, "log")?)?;
        let run = with_output(id, log, true, || {
            check_cancelled()?;
            execute(&task, plan)
        });
        self.finish(id, run.as_ref().map(Value::clone))
    }

    pub fn run_sync<T>(
        &self,
        agent: &str,
        config: &Config,
        task: &str,
        execute: impl FnOnce(&str) -> Result<T>,
        job_result: impl FnOnce(&T) -> Value,
    ) -> Result<T> {
        let (id, log) = {
            let _lock = self.lock()?;
            let (id, log) = self.reserve_id(job_seed())?;
            self.save(&Job::running(
                id.clone(),
                agent,
                config,
                task,
                process::id(),
            ))?;
            (id, log)
        };
        let run = with_output(&id, log, false, || execute(&id));
        let finish = self.finish(&id, run.as_ref().map(job_result));
        let result = run?;
        finish?;
        Ok(result)
    }

    fn finish(&self, id: &str, run: Result<Value, &anyhow::Error>) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if job.status != Status::Running {
            return Ok(());
        }
        job.finished = Some(Utc::now());
        job.plan = None;
        match run {
            Ok(mut result) => {
                let reply = result
                    .as_object_mut()
                    .and_then(|value| value.remove("text"));
                let reply = reply
                    .as_ref()
                    .and_then(Value::as_str)
                    .context("missing job reply")?;
                atomic_write(&self.path(id, "md")?, reply.as_bytes())?;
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
            }
            Err(error) => {
                job.status = if job.violation.is_none() && error.is::<crate::adapter::CallTimeout>()
                {
                    Status::Timeout
                } else {
                    Status::Failed
                };
                job.error = Some(format!("{error:#}"));
            }
        }
        self.save(&job)
    }

    pub fn session_job(&self, prefix: &str, agent: Option<&str>) -> Result<SessionJob> {
        let job = self.read(&self.resolve(prefix)?)?;
        if let Some(agent) = agent {
            ensure!(
                job.agent == agent,
                "job {} belongs to {}, expected {agent}",
                job.id,
                job.agent
            );
        }
        let session = job
            .session
            .with_context(|| format!("job {} has no session", job.id))?;
        Ok(SessionJob {
            id: job.id,
            agent: job.agent,
            session,
        })
    }

    pub(crate) fn latest_session(&self, agent: &str) -> Result<Option<(DateTime<Utc>, String)>> {
        let mut latest = None;
        for id in self.ids()? {
            let Some(job) = self.scanned(&id) else {
                continue;
            };
            if job.agent == agent
                && let Some(session) = job.session
            {
                let time = job.session_at.or(job.finished).unwrap_or(job.started);
                if latest.as_ref().is_none_or(|(prev, _)| time > *prev) {
                    latest = Some((time, session));
                }
            }
        }
        Ok(latest)
    }

    pub(crate) fn record_call(
        &self,
        id: &str,
        session: Option<&str>,
        changes: Option<String>,
        violation: Option<String>,
    ) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        if let Some(session) = session {
            job.session = Some(session.into());
            job.session_at = Some(Utc::now());
        }
        job.changes = changes;
        job.violation = violation;
        self.save(&job)
    }

    pub(crate) fn save_reply(&self, id: &str, text: &str) -> Result<()> {
        atomic_write(&self.path(id, "md")?, text.as_bytes())
    }

    pub(crate) fn previous_task(&self, id: &str, agent: &str, session: &str) -> Result<String> {
        let Some(job) = self.scanned(id) else {
            return Ok("Previous task and reply are unavailable.".into());
        };
        let same_session = job.agent == agent && job.session.as_deref() == Some(session);
        let reply = if same_session {
            match fs::read_to_string(self.path(id, "md")?) {
                Ok(text) => Some(text),
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => return Err(error.into()),
            }
        } else {
            None
        };
        let short = |value: &str| {
            let mut chars = value.chars();
            let mut excerpt: String = chars.by_ref().take(1_500).collect();
            if chars.next().is_some() {
                excerpt.push('…');
            }
            excerpt
        };
        let mut text = format!(
            "Previous task\n{}\n\nPrevious final reply\n{}",
            short(&job.task),
            short(reply.as_deref().unwrap_or("No final reply was recorded."))
        );
        if same_session && let Some(changes) = job.changes {
            text.push_str(&format!("\n\nWorkspace changes\n{}", short(&changes)));
        }
        Ok(text)
    }

    pub fn attempt(&self, id: &str, agent: &str, config: &Config) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        ensure!(job.status == Status::Running, "job cancelled");
        if job.agent != agent {
            job.session = None;
            job.session_at = None;
        }
        job.agent = agent.into();
        job.role.clone_from(&config.role);
        job.model = config.effective_model(agent);
        job.effort = config.effort;
        job.estimate = config.estimate;
        job.timeout_seconds = Some(config.timeout.as_secs_f64());
        job.hard_timeout_seconds = Some(config.hard_timeout.as_secs_f64());
        self.save(&job)?;
        update_cli(|cli| *cli = CliProgress::default());
        Ok(())
    }

    fn handoff_result(&self, id: &str) -> PathBuf {
        self.0
            .with_file_name("deliverables")
            .join("handoff")
            .join(format!("{id}.result.md"))
    }

    fn refresh(&self, job: &mut Job) -> Result<()> {
        if job.status == Status::Handoff
            && let Some(finished) = handoff_finished(&self.handoff_result(&job.id), job.started)
        {
            job.status = Status::Done;
            job.finished = Some(finished);
            self.save(job)?;
        }
        if job.status == Status::Running
            && (job.birth.is_none() || process_birth(job.pid) != job.birth)
        {
            job.status = Status::Failed;
            job.error = Some("stale job: runner exited without recording a result".into());
            job.finished = Some(Utc::now());
            job.plan = None;
            self.save(job)?;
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
            let mut jobs = self
                .ids()?
                .iter()
                .filter_map(|id| self.scanned(id))
                .collect::<Vec<_>>();
            jobs.sort_unstable_by_key(|job| std::cmp::Reverse(job.started));
            jobs.truncate(RECENT);
            for job in &mut jobs {
                self.refresh(job)?;
            }
            drop(lock);
            let jobs = jobs
                .iter()
                .map(|job| self.poll_view(job, progress_chars, polls.as_deref_mut(), true))
                .collect::<Result<Vec<_>>>()?;
            return Ok(json!({"jobs": jobs}));
        };
        let mut job = self.read(&self.resolve(id)?)?;
        self.refresh(&mut job)?;
        drop(lock);
        self.poll_view(&job, progress_chars, polls, false)
    }

    fn poll_view(
        &self,
        job: &Job,
        progress_chars: usize,
        polls: Option<&mut JobPolls>,
        list: bool,
    ) -> Result<Value> {
        if let Some(polls) = polls {
            if job.status == Status::Running {
                let log = fs::metadata(self.path(&job.id, "log")?)
                    .ok()
                    .map(|log| (log.len(), log.modified().ok()));
                let current = PollSnapshot {
                    log,
                    agent: job.agent.clone(),
                    progress_chars,
                };
                if polls.0.get(&job.id) == Some(&current) {
                    let seconds = (Utc::now() - job.started).num_seconds().max(0);
                    let elapsed = if seconds >= 60 {
                        format!("{}m", seconds / 60)
                    } else {
                        format!("{seconds}s")
                    };
                    let message = format!("running {elapsed}, no new output");
                    return Ok(if list {
                        json!({"id": job.id, "status": job.status, "message": message})
                    } else {
                        message.into()
                    });
                }
                let view = self.view(job, progress_chars)?;
                polls.0.insert(job.id.clone(), current);
                return Ok(view);
            }
            polls.0.remove(&job.id);
        }
        self.view(job, progress_chars)
    }

    pub fn wait(&self, prefix: &str, timeout: Option<Duration>) -> Result<Value> {
        let id = self.resolve(prefix)?;
        let started = Instant::now();
        loop {
            let pending = {
                let _lock = self.lock()?;
                let mut job = self.read(&id)?;
                self.refresh(&mut job)?;
                job.status.pending()
            };
            if !pending {
                return self.result(&id);
            }
            let interval = Duration::from_millis(50);
            let sleep = match timeout {
                Some(timeout) => {
                    let remaining = timeout.saturating_sub(started.elapsed());
                    ensure!(!remaining.is_zero(), "timed out waiting for job {id}");
                    interval.min(remaining)
                }
                None => interval,
            };
            thread::sleep(sleep);
        }
    }

    pub fn result(&self, id: &str) -> Result<Value> {
        let _lock = self.lock()?;
        let id = self.resolve(id)?;
        let mut job = self.read(&id)?;
        self.refresh(&mut job)?;
        let result = match job.status {
            Status::Done if job.handoff => Ok(json!({
                "agent": job.agent,
                "text": read_handoff_reply(&self.handoff_result(&id))?,
                "seconds": (job.finished.unwrap_or(job.started) - job.started).num_seconds(),
            })),
            Status::Done => {
                let mut result = job.result.clone().context("missing job result")?;
                result["text"] = fs::read_to_string(self.path(&id, "md")?)?.into();
                Ok(result)
            }
            Status::Running | Status::Handoff => bail!("job {id} is still running"),
            _ => Err(anyhow::anyhow!(
                "job {id}: {}",
                job.error.as_deref().unwrap_or("failed")
            )),
        };
        if job.seen_at.is_none() {
            job.seen_at = Some(Utc::now());
            self.save(&job)?;
        }
        result
    }

    pub fn cancel(&self, id: &str) -> Result<Value> {
        let lock = self.lock()?;
        let id = self.resolve(id)?;
        let mut job = self.read(&id)?;
        self.refresh(&mut job)?;
        ensure!(job.status.pending(), "job {id} is no longer running");
        if job.status == Status::Running {
            ensure!(job.plan.is_some(), "only background jobs can be cancelled");
            interrupt(&job)?;
        }
        job.status = Status::Failed;
        job.error = Some("cancelled".into());
        job.finished = Some(Utc::now());
        job.plan = None;
        self.save(&job)?;
        drop(lock);
        self.view(&job, DEFAULT_PROGRESS_CHARS)
    }

    fn view(&self, job: &Job, progress_chars: usize) -> Result<Value> {
        let finished = job.finished.unwrap_or_else(Utc::now);
        let elapsed = (finished - job.started).num_milliseconds().max(0) as f64 / 1000.0;
        let progress = if job.handoff {
            let mut text = String::new();
            if job.status == Status::Done {
                push_text(
                    &mut text,
                    &read_handoff_reply(&self.handoff_result(&job.id))?,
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
        Ok(json!({
            "id": job.id, "agent": job.agent, "model": job.model, "effort": job.effort, "task": job.task,
            "started": job.started, "finished": job.finished, "status": job.status, "pid": job.pid,
            "estimate": job.estimate, "timeout_seconds": job.timeout_seconds, "seen_at": job.seen_at,
            "hard_timeout_seconds": job.hard_timeout_seconds,
            "session": job.session, "error": job.error, "elapsed": elapsed,
            "handoff_result": job.handoff.then(|| self.handoff_result(&job.id)),
            "progress": progress, "changes": job.changes, "role": job.role, "violation": job.violation,
        }))
    }
}

fn handoff_path(room: &Path, id: &str, extension: &str) -> PathBuf {
    room.join("deliverables")
        .join("handoff")
        .join(format!("{id}.{extension}"))
}

fn handoff_finished(path: &Path, started: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() {
        return None;
    }
    Some(DateTime::<Utc>::from(meta.modified().ok()?).max(started))
}

fn read_handoff_reply(path: &Path) -> Result<String> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK);
    }
    ensure!(
        path.symlink_metadata()?.is_file(),
        "handoff reply must be a regular file"
    );
    let mut file = options.open(path)?;
    ensure!(
        file.metadata()?.is_file(),
        "handoff reply must be a regular file"
    );
    let mut reply = String::new();
    file.read_to_string(&mut reply)?;
    Ok(reply)
}

fn runner_path(current: Option<&Path>, path: Option<OsString>) -> Option<PathBuf> {
    let executable = |path: &Path| {
        path.metadata()
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    if let Some(current) = current {
        let current = current.as_os_str();
        let real = current
            .as_bytes()
            .strip_suffix(b" (deleted)")
            .map_or(current, OsStr::from_bytes);
        let real = Path::new(real);
        if executable(real) {
            return Some(real.to_owned());
        }
    }
    let cwd = env::current_dir().ok();
    env::split_paths(&path?).find_map(|dir| {
        let roomia = if dir.is_absolute() {
            dir.join("roomia")
        } else {
            cwd.as_ref()?.join(dir).join("roomia")
        };
        executable(&roomia).then_some(roomia)
    })
}

fn push_text(text: &mut String, part: &str, limit: usize) {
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

fn progress(path: &Path, completed_reply: Option<&Path>, limit: usize) -> Result<Value> {
    let mut text = String::new();
    let mut events = 0;
    let mut text_events = 0;
    match File::open(path) {
        Ok(file) => {
            let mut reader = BufReader::new(file);
            let mut line = Vec::new();
            while reader.read_until(b'\n', &mut line)? != 0 {
                if let Ok(event) = serde_json::from_slice::<Value>(&line)
                    && (event["type"].is_string() || event["conversation_id"].is_string())
                {
                    events += 1;
                    let mut has_text = false;
                    if let Some(part) = claude::result_text(&event) {
                        // Claude repeats the streamed answer in its result.
                        text.clear();
                        push_text(&mut text, part, limit);
                        has_text = !part.is_empty();
                    } else {
                        let part = codex::event_text(&event)
                            .or_else(|| opencode::event_text(&event))
                            .or_else(|| agy::event_text(&event));
                        for part in part.into_iter().chain(claude::assistant_text(&event)) {
                            push_text(&mut text, part, limit);
                            has_text |= !part.is_empty();
                        }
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

thread_local! {
    static OUTPUT: RefCell<Option<JobOutput>> = const { RefCell::new(None) };
}

struct JobOutput {
    id: String,
    log: File,
    cancellable: bool,
    cli: CliProgress,
    log_error: Option<io::Error>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct CliProgress {
    pub spawned: bool,
    pub succeeded: bool,
    pub replied: bool,
    pub retry_safe: bool,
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

fn job_seed() -> u32 {
    RandomState::new().hash_one(Utc::now()) as u32 % ID_SPACE
}

fn with_output<T>(id: &str, log: File, cancellable: bool, run: impl FnOnce() -> T) -> T {
    OUTPUT.set(Some(JobOutput {
        id: id.into(),
        log,
        cancellable,
        cli: CliProgress::default(),
        log_error: None,
    }));
    let result = run();
    OUTPUT.set(None);
    result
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
            && let Err(error) = output.log.write_all(bytes)
        {
            output.log_error = Some(error);
        }
    });
}

pub fn check_cancelled() -> Result<()> {
    #[cfg(target_os = "linux")]
    ensure!(
        !crate::platform::linux::worker_stop_requested(),
        "job cancelled"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
pub(crate) fn process_birth(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    fields.nth(18)?.parse().ok()
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn process_birth(_pid: u32) -> Option<u64> {
    None
}

#[cfg(target_os = "linux")]
fn detach(command: &mut Command) -> Result<()> {
    use std::os::unix::process::CommandExt;
    // setsid is async signal safe between fork and exec.
    unsafe { command.pre_exec(|| nix::unistd::setsid().map(|_| ()).map_err(io::Error::from)) };
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn detach(_command: &mut Command) -> Result<()> {
    bail!("background jobs require Linux")
}

#[cfg(target_os = "linux")]
fn install_cancel_handler() -> Result<()> {
    crate::platform::linux::install_worker_shutdown()
}

#[cfg(not(target_os = "linux"))]
fn install_cancel_handler() -> Result<()> {
    bail!("background jobs require Linux")
}

#[cfg(target_os = "linux")]
fn interrupt(job: &Job) -> Result<()> {
    use nix::{
        sys::signal::{Signal, killpg},
        unistd::Pid,
    };
    let pid = job.pid;
    ensure!(pid > 1, "invalid job process group");
    let args = fs::read(format!("/proc/{pid}/cmdline")).context("job runner exited")?;
    let args = args.strip_suffix(b"\0").unwrap_or(&args);
    let mut args = args.rsplit(|byte| *byte == 0);
    ensure!(
        args.next() == Some(job.id.as_bytes())
            && args.next() == Some(b"job-run")
            && process_birth(pid) == job.birth,
        "job runner identity changed"
    );
    // The runner interrupts its active adapter, which kills and reaps the CLI group.
    killpg(Pid::from_raw(i32::try_from(pid)?), Signal::SIGTERM)?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn interrupt(_job: &Job) -> Result<()> {
    bail!("background jobs require Linux")
}

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(jobs.latest_session("codex")?.unwrap().1, "session");
        assert_eq!(jobs.session_job("abc", None)?.session, "session");
        assert!(jobs.session_job("abcf", None).is_err());
        Ok(())
    }

    #[test]
    fn resolves_replaced_executable_or_searches_path() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let replacement = dir.path().join("installed-roomia");
        let deleted = dir.path().join("installed-roomia (deleted)");
        let fallback_dir = dir.path().join("bin");
        fs::create_dir(&fallback_dir)?;
        let fallback = fallback_dir.join("roomia");
        fs::write(&fallback, "")?;
        let path = Some(fallback_dir.into_os_string());
        assert_eq!(runner_path(Some(&deleted), path.clone()), None);
        fs::set_permissions(&fallback, fs::Permissions::from_mode(0o700))?;
        assert_eq!(
            runner_path(Some(&deleted), path.clone()),
            Some(fallback.clone())
        );
        assert_eq!(runner_path(None, path.clone()), Some(fallback));
        fs::write(&replacement, "")?;
        fs::set_permissions(&replacement, fs::Permissions::from_mode(0o700))?;
        assert_eq!(runner_path(Some(&deleted), path), Some(replacement));
        Ok(())
    }

    #[test]
    fn reserves_short_ids_and_resolves_only_unique_prefixes() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let jobs = Jobs(dir.path().into());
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
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn poll_replies_are_per_job_and_change_with_new_output() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let jobs = Jobs(dir.path().into());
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
            jobs.poll_status(Some("test1"), 5, &mut polls)?,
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
            json!({"id": "test1", "status": "running", "message": "running 4m, no new output"})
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
