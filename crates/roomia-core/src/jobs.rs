use std::{
    cell::RefCell,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{self, Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
    thread,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{room::Room, room::atomic_write};

const RECENT: usize = 20;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
enum Status {
    Running,
    Done,
    Failed,
    Timeout,
}

#[derive(Deserialize, Serialize)]
struct Job {
    id: String,
    agent: String,
    model: Option<String>,
    task: String,
    started: DateTime<Utc>,
    finished: Option<DateTime<Utc>>,
    status: Status,
    pid: u32,
    session: Option<String>,
    error: Option<String>,
    #[serde(default)]
    birth: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plan: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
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

    pub fn start(
        &self,
        room: &Room,
        agent: &str,
        model: Option<&str>,
        task: &str,
        plan: Value,
    ) -> Result<Value> {
        static SERIAL: AtomicU64 = AtomicU64::new(0);
        let _lock = self.lock()?;
        let started = Utc::now();
        let id = format!(
            "{}-{}-{}",
            started.timestamp_micros(),
            process::id(),
            SERIAL.fetch_add(1, Ordering::Relaxed)
        );
        let log = OpenOptions::new()
            .append(true)
            .create_new(true)
            .open(self.path(&id, "log")?)?;
        let mut command = Command::new(std::env::current_exe()?);
        command
            .arg("--room")
            .arg(room.path())
            .args(["job-run", &id])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(log);
        detach(&mut command)?;
        let mut child = command.spawn().context("could not start job runner")?;
        let job = Job {
            id,
            agent: agent.into(),
            model: model.map(str::to_owned),
            task: task.into(),
            started,
            finished: None,
            status: Status::Running,
            pid: child.id(),
            session: None,
            error: None,
            birth: process_birth(child.id()),
            plan: Some(plan),
            result: None,
        };
        let result = self.save(&job);
        if result.is_err() {
            let _ = child.kill();
        }
        thread::spawn(move || {
            let _ = child.wait();
        });
        result?;
        Ok(json!({"id": job.id, "status": job.status, "agent": job.agent, "model": job.model}))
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
        let run = with_output(log, || {
            check_cancelled()?;
            execute(&task, plan)
        });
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
                job.session = result["session_id"].as_str().map(str::to_owned);
                if let Some(agent) = result["agent"].as_str() {
                    job.agent = agent.into();
                }
                job.model = result["model"].as_str().map(str::to_owned);
                job.result = Some(result);
                job.status = Status::Done;
            }
            Err(error) => {
                job.status = if error.is::<crate::adapter::CallTimeout>() {
                    Status::Timeout
                } else {
                    Status::Failed
                };
                job.error = Some(format!("{error:#}"));
            }
        }
        self.save(&job)
    }

    pub fn attempt(&self, id: &str, agent: &str, model: Option<&str>) -> Result<()> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        ensure!(job.status == Status::Running, "job cancelled");
        job.agent = agent.into();
        job.model = model.map(str::to_owned);
        self.save(&job)
    }

    fn refresh(&self, job: &mut Job) -> Result<()> {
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
        let _lock = self.lock()?;
        if let Some(id) = id {
            let mut job = self.read(id)?;
            self.refresh(&mut job)?;
            return self.view(&job);
        }
        let mut ids = Vec::new();
        for entry in fs::read_dir(&self.0)? {
            let path = entry?.path();
            if path
                .extension()
                .is_some_and(|extension| extension == "json")
                && let Some(id) = path.file_stem().and_then(|stem| stem.to_str())
            {
                ids.push(id.to_owned());
            }
        }
        ids.sort_unstable_by(|a, b| b.cmp(a));
        let jobs = ids
            .iter()
            .take(RECENT)
            .map(|id| {
                let mut job = self.read(id)?;
                self.refresh(&mut job)?;
                self.view(&job)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(json!({"jobs": jobs}))
    }

    pub fn result(&self, id: &str) -> Result<Value> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        self.refresh(&mut job)?;
        match job.status {
            Status::Done => {
                let mut result = job.result.context("missing job result")?;
                result["text"] = fs::read_to_string(self.path(id, "md")?)?.into();
                Ok(result)
            }
            Status::Running => bail!("job {id} is still running"),
            _ => bail!("job {id}: {}", job.error.as_deref().unwrap_or("failed")),
        }
    }

    pub fn cancel(&self, id: &str) -> Result<Value> {
        let _lock = self.lock()?;
        let mut job = self.read(id)?;
        self.refresh(&mut job)?;
        ensure!(
            job.status == Status::Running,
            "job {id} is no longer running"
        );
        interrupt(&job)?;
        job.status = Status::Failed;
        job.error = Some("cancelled".into());
        job.finished = Some(Utc::now());
        job.plan = None;
        self.save(&job)?;
        self.view(&job)
    }

    fn view(&self, job: &Job) -> Result<Value> {
        let finished = job.finished.unwrap_or_else(Utc::now);
        let elapsed = (finished - job.started).num_milliseconds().max(0) as f64 / 1000.0;
        Ok(json!({
            "id": job.id, "agent": job.agent, "model": job.model, "task": job.task,
            "started": job.started, "finished": job.finished, "status": job.status, "pid": job.pid,
            "session": job.session, "error": job.error, "elapsed": elapsed,
            "log": tail(&self.path(&job.id, "log")?)?,
        }))
    }
}

fn tail(path: &Path) -> Result<Vec<String>> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let end = file.metadata()?.len();
    let mut offset = end;
    let mut buffer = [0; 8192];
    let mut breaks = 0;
    let start = 'scan: loop {
        if offset == 0 {
            break 0;
        }
        let size = offset.min(buffer.len() as u64) as usize;
        offset -= size as u64;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut buffer[..size])?;
        for index in (0..size).rev() {
            let position = offset + index as u64;
            if buffer[index] == b'\n' && position + 1 != end {
                breaks += 1;
                if breaks == 20 {
                    break 'scan position + 1;
                }
            }
        }
    };
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(end - start).read_to_end(&mut bytes)?;
    Ok(String::from_utf8_lossy(&bytes)
        .lines()
        .map(str::to_owned)
        .collect())
}

thread_local! {
    static OUTPUT: RefCell<Option<File>> = const { RefCell::new(None) };
}

fn with_output<T>(log: File, run: impl FnOnce() -> T) -> T {
    OUTPUT.set(Some(log));
    let result = run();
    OUTPUT.set(None);
    result
}

pub(crate) fn active() -> bool {
    OUTPUT.with_borrow(Option::is_some)
}

pub(crate) fn output(bytes: &[u8]) -> Result<()> {
    OUTPUT.with_borrow_mut(|output| {
        if let Some(file) = output {
            file.write_all(bytes)?;
        }
        Ok(())
    })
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
fn process_birth(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let mut fields = stat.rsplit_once(')')?.1.split_whitespace();
    if matches!(fields.next()?, "Z" | "X") {
        return None;
    }
    fields.nth(18)?.parse().ok()
}

#[cfg(not(target_os = "linux"))]
fn process_birth(_pid: u32) -> Option<u64> {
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
