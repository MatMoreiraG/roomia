use std::{
    collections::{HashSet, VecDeque},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;

use crate::{
    adapter::{Adapter, spawn},
    adapters::local::LocalPowerUnavailable,
    room::{Room, atomic_write},
    state::UnlockOnDrop,
    trust,
    workspace::{Access, Workspace},
};

mod approvals;

use approvals::Approval;

const POLL: Duration = Duration::from_secs(60);
const VERIFY_TIMEOUT: Duration = Duration::from_secs(600);
const TIMESTAMP: &str = "%Y%m%dT%H%M%S%9fZ";

#[derive(Debug, PartialEq, Eq)]
struct Task<'a> {
    agent: &'a str,
    verify: Option<&'a str>,
    repeat: bool,
    prompt: &'a str,
}

impl<'a> Task<'a> {
    fn parse(contents: &'a str) -> Result<Self> {
        let mut task = Self {
            agent: "local",
            verify: None,
            repeat: false,
            prompt: contents.trim(),
        };
        let mut rest = contents;
        while let Some((line, next)) = rest.split_once('\n') {
            let line = line.trim();
            if line.is_empty() && rest.len() < contents.len() {
                task.prompt = next.trim();
                return Ok(task);
            }
            let Some((key, value)) = line.split_once(':') else {
                break;
            };
            // Verification commands can contain arbitrary colons.
            let value = value.trim();
            match key {
                "agent" if !value.is_empty() => task.agent = value,
                "verify" if !value.is_empty() => task.verify = Some(value),
                "repeat" => task.repeat = value.parse().context("repeat must be true or false")?,
                "agent" | "verify" => bail!("{key} must have a value"),
                _ => break,
            }
            rest = next;
        }
        ensure!(
            rest.len() == contents.len(),
            "expected a blank line after backlog headers"
        );
        Ok(task)
    }
}

pub fn add(
    room: &Room,
    prompt: &str,
    agent: Option<&str>,
    verify: Option<&str>,
    repeat: bool,
) -> Result<PathBuf> {
    ensure!(!prompt.trim().is_empty(), "task must have a prompt");
    let agent = agent.unwrap_or("local");
    ensure!(
        !agent.trim().is_empty() && !agent.contains(['\n', '\r']),
        "invalid agent header"
    );
    ensure!(
        verify.is_none_or(|cmd| !cmd.trim().is_empty() && !cmd.contains(['\n', '\r'])),
        "verify must be a nonempty single-line command"
    );
    let backlog = room.path().join("backlog");
    fs::create_dir_all(&backlog)?;
    let lock = File::open(&backlog)?;
    lock.lock()?;
    let mut contents = format!("agent: {agent}\n");
    if let Some(cmd) = verify {
        contents.push_str(&format!("verify: {cmd}\n"));
    }
    if repeat {
        contents.push_str("repeat: true\n");
    }
    contents.push_str(&format!("\n{}\n", prompt.trim()));
    let path = loop {
        let id = format!("{}-{}.md", timestamp(), std::process::id());
        let path = queued_path(&backlog, &id);
        if !path.try_exists()? {
            break path;
        }
    };
    approvals::record(
        &approvals::path(room)?,
        [Approval::new(&path, contents.as_bytes())?],
    )?;
    atomic_write(&path, contents.as_bytes())?;
    Ok(path)
}

fn timestamp() -> String {
    Utc::now().format(TIMESTAMP).to_string()
}

fn queued_path(backlog: &Path, id: &str) -> PathBuf {
    backlog.join(format!("{}--{id}", timestamp()))
}

fn queued(backlog: &Path) -> Result<Vec<PathBuf>> {
    let entries = match fs::read_dir(backlog) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "md") && entry.file_type()?.is_file() {
            paths.push(path);
        }
    }
    paths.sort_unstable();
    Ok(paths)
}

pub fn list(room: &Room) -> Result<Vec<(PathBuf, bool)>> {
    let approved = approvals::read(&approvals::path(room)?)?;
    queued(&room.path().join("backlog"))?
        .into_iter()
        .map(|path| {
            let bytes = fs::read(&path)?;
            let approved = approved.contains(&Approval::new(&path, &bytes)?);
            Ok((path, approved))
        })
        .collect()
}

pub fn approve(room: &Room, target: &str, mut output: impl Write) -> Result<()> {
    approve_with(room, target, |preview| {
        write!(output, "{preview}")?;
        output.flush()?;
        Ok(true)
    })?;
    Ok(())
}

pub fn approve_with(
    room: &Room,
    target: &str,
    confirm: impl FnOnce(&str) -> Result<bool>,
) -> Result<bool> {
    let backlog = room.path().join("backlog");
    if !backlog.try_exists()? && target == "all" {
        return Ok(false);
    }
    let lock = File::open(&backlog)?;
    lock.lock()?;
    let guard = UnlockOnDrop(lock);
    let mut entries = Vec::new();
    let mut preview = String::new();
    for path in queued(&backlog)? {
        let name = path.file_name().unwrap_or_default();
        if target != "all" && name != target {
            continue;
        }
        let content = fs::read_to_string(&path)?;
        let task = Task::parse(&content).with_context(|| format!("reading {}", path.display()))?;
        preview.push_str(&format!(
            "{} — verify {}\n",
            name.to_string_lossy(),
            task.verify
                .map_or_else(|| "none".into(), |command| format!("{command:?}"))
        ));
        entries.push((Approval::new(&path, content.as_bytes())?, path, content));
    }
    ensure!(
        target == "all" || !entries.is_empty(),
        "no backlog task named {target}"
    );
    drop(guard);
    if entries.is_empty() || !confirm(&preview)? {
        return Ok(false);
    }

    let lock = File::open(&backlog)?;
    lock.lock()?;
    let _guard = UnlockOnDrop(lock);
    for (_, path, content) in &entries {
        ensure!(
            fs::read(path)? == content.as_bytes(),
            "backlog task changed during approval: {}",
            path.display()
        );
    }
    approvals::record(
        &approvals::path(room)?,
        entries.into_iter().map(|(entry, _, _)| entry),
    )?;
    Ok(true)
}

pub fn run(
    room: &Room,
    once: bool,
    max_duration: Option<Duration>,
    stop: impl Fn() -> bool,
    resolve: impl Fn(&str, &str) -> Result<Box<dyn Adapter>>,
) -> Result<()> {
    let backlog = room.path().join("backlog");
    for dir in ["done", "failed", "log"] {
        fs::create_dir_all(backlog.join(dir))?;
    }
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(backlog.join(".worker.lock"))?;
    lock.try_lock()
        .context("could not acquire room worker lock")?;
    if !trust::is_trusted(room)? {
        eprintln!("{}; ignoring backlog.verify", trust::notice(room));
    }
    let started = Instant::now();
    let stopping = || stop() || max_duration.is_some_and(|limit| started.elapsed() >= limit);
    let approval_file = approvals::path(room)?;
    let mut pending = HashSet::new();
    let pending_file = approval_file.with_extension("pending");
    while !stopping() {
        let approved = approvals::read(&approval_file)?;
        let mut next = None;
        for path in queued(&backlog)? {
            let content = match fs::read(&path) {
                Ok(content) => content,
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            let entry = Approval::new(&path, &content)?;
            if approved.contains(&entry) {
                next = Some((path, content));
                break;
            }
            if pending.insert(entry.clone()) && approvals::record(&pending_file, [entry])? {
                eprintln!("{}: pending approval", path.display());
            }
        }
        match next {
            Some((path, content)) if !stopping() => {
                if run_task(room, &backlog, &approval_file, &path, &content, &resolve)? {
                    if once {
                        break;
                    }
                    continue;
                }
            }
            None if once => break,
            _ => {}
        }
        let waiting = Instant::now();
        while !stopping() && waiting.elapsed() < POLL {
            let mut sleep = POLL.saturating_sub(waiting.elapsed());
            if let Some(limit) = max_duration {
                sleep = sleep.min(limit.saturating_sub(started.elapsed()));
            }
            thread::sleep(sleep.min(Duration::from_millis(200)));
        }
    }
    // A concurrent fork can briefly retain a copy of the lock descriptor.
    lock.unlock()?;
    Ok(())
}

fn run_task(
    room: &Room,
    backlog: &Path,
    approval_file: &Path,
    path: &Path,
    contents: &[u8],
    resolve: &impl Fn(&str, &str) -> Result<Box<dyn Adapter>>,
) -> Result<bool> {
    let started = Instant::now();
    let name = path.file_name().context("missing backlog filename")?;
    let parsed = std::str::from_utf8(contents)
        .context("backlog task must be UTF-8")
        .and_then(Task::parse);
    let mut agent = "unknown".to_owned();
    let mut verification = String::from("skipped");
    let mut verified = true;
    let reply = match &parsed {
        Err(error) => Err(anyhow::anyhow!("{error:#}")),
        Ok(task) => {
            agent = task.agent.to_owned();
            let mut merge_blocked = false;
            let reply = (|| {
                ensure!(!task.prompt.is_empty(), "task must have a prompt");
                let adapter = resolve(task.agent, task.prompt)?;
                agent = adapter.name().to_owned();
                let turn = adapter.call(room, task.prompt)?;
                merge_blocked = turn.worktree_merge_blocked;
                if merge_blocked {
                    bail!("{}\n\n{}", turn.text, turn.warning.unwrap_or_default());
                }
                Ok(turn.text)
            })();
            if reply
                .as_ref()
                .is_err_and(|err| err.is::<LocalPowerUnavailable>())
            {
                return Ok(false);
            }
            if let Some(cmd) = task.verify {
                if merge_blocked {
                    verification = "skipped (the job branch could not be merged)".into();
                } else if reply.is_err() {
                    verification = "skipped (the task failed)".into();
                } else if !trust::is_trusted(room)? {
                    verification =
                        format!("skipped (untrusted workspace): {}", trust::notice(room));
                } else {
                    let _workspace = Workspace::lock(room, Access::Exclusive)?;
                    if fs::read(path).is_ok_and(|current| current == contents) {
                        (verified, verification) = verify(room, cmd);
                    }
                }
            }
            reply
        }
    };
    let success = reply.is_ok() && verified;
    let reply = reply.unwrap_or_else(|error| format!("Agent error: {error:#}"));
    let status = if success { "done" } else { "failed" };
    let seconds = started.elapsed().as_secs_f64();
    let now = Utc::now().to_rfc3339();
    let result = format!(
        "\n\n## {now} — {status} ({agent}, {seconds:.2} s)\n\n{reply}\n\n### Verification\n\n{verification}\n"
    );
    let lock = File::open(backlog)?;
    lock.lock()?;
    if !fs::read(path).is_ok_and(|current| current == contents) {
        // A replacement task will need approval for its own contents.
        return Ok(true);
    }
    if parsed.is_ok_and(|task| task.repeat) {
        let name = name
            .to_str()
            .context("repeat task filename must be UTF-8")?;
        let id = requeue_parts(name).map_or(name, |(_, id)| id);
        let mut destination = queued_path(backlog, id);
        if let Some(latest) = queued(backlog)?.pop().filter(|p| p >= &destination) {
            // Hand-named files can sort after timestamps. Extend their sort key when needed.
            let latest_name = latest
                .file_name()
                .and_then(|name| name.to_str())
                .context("cannot requeue after a non-UTF-8 filename")?;
            let ordering = requeue_parts(latest_name).map_or(latest_name, |(ordering, _)| ordering);
            destination = backlog.join(format!("{ordering}~{}--{id}", timestamp()));
            if destination <= latest {
                destination = backlog.join(format!("{latest_name}~{}--{id}", timestamp()));
            }
        }
        let mut log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(backlog.join("log").join(id))?;
        log.write_all(result.as_bytes())?;
        approvals::record(approval_file, [Approval::new(&destination, contents)?])?;
        fs::rename(path, destination)?;
    } else {
        let mut destination = backlog.join(status).join(name);
        if destination.try_exists()? {
            destination = queued_path(&backlog.join(status), &name.to_string_lossy());
        }
        atomic_write(
            path,
            format!("{}{result}", String::from_utf8_lossy(contents)).as_bytes(),
        )?;
        fs::rename(path, destination)?;
    }

    let summary = format!(
        "{now} — worker: {} {status} ({agent}, {seconds:.2} s)",
        name.to_string_lossy().replace(['\r', '\n'], " ")
    );
    eprintln!("{summary}");
    room.append("minutes.md", &format!("\n## {summary}\n"))?;
    Ok(true)
}

fn requeue_parts(name: &str) -> Option<(&str, &str)> {
    name.match_indices("--").find_map(|(index, _)| {
        let prefix = &name[..index];
        let (ordering, stamp) = prefix.rsplit_once('~').unwrap_or(("", prefix));
        chrono::NaiveDateTime::parse_from_str(stamp, TIMESTAMP).ok()?;
        Some((ordering, &name[index + 2..]))
    })
}

fn verify(room: &Room, script: &str) -> (bool, String) {
    let mut cmd = Command::new("/bin/sh");
    // Merge streams before executing so the output tail keeps its original order.
    cmd.arg("-c")
        .arg(format!("exec 2>&1\n{script}"))
        .current_dir(room.workspace());
    let mut lines = VecDeque::new();
    let output = spawn(cmd, VERIFY_TIMEOUT, |line| {
        if lines.len() == 40 {
            lines.pop_front();
        }
        lines.push_back(String::from_utf8_lossy(line).into_owned());
        Ok(())
    });
    let (success, status) = match output {
        Ok(output) => (output.status.success(), output.status.to_string()),
        Err(error) => (false, format!("{error:#}")),
    };
    (
        success,
        format!("{status}\n{}", lines.into_iter().collect::<String>()),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{adapter::Turn, quota::Quota};

    struct Fake;

    impl Adapter for Fake {
        fn name(&self) -> &str {
            "fake"
        }
        fn call(&self, _: &Room, prompt: &str) -> Result<Turn> {
            ensure!(prompt != "error", "fixture error");
            Ok(Turn {
                session_id: "fixture".into(),
                text: format!("reply to {prompt}"),
                usage: Default::default(),
                seconds: 0.0,
                metrics: Default::default(),
                session_totals: None,
                warning: None,
                worktree_merge_blocked: false,
                cost_note: None,
            })
        }
        fn interactive_cmd(&self, _: &Room) -> Option<Command> {
            None
        }
        fn quota(&self, _: &Room) -> Quota {
            unreachable!()
        }
    }

    fn once(room: &Room) -> Result<()> {
        run(
            room,
            true,
            None,
            || false,
            |agent, _| {
                assert_eq!(agent, "fake");
                Ok(Box::new(Fake))
            },
        )
    }

    #[test]
    fn parses_headers_and_plain_markdown() -> Result<()> {
        assert_eq!(
            Task::parse("agent: auto\r\nrepeat: true\r\nverify: echo a:b\r\n\r\n# Task\r\n")?,
            Task {
                agent: "auto",
                verify: Some("echo a:b"),
                repeat: true,
                prompt: "# Task"
            }
        );
        assert_eq!(
            Task::parse("# Task\n\nDo work.")?,
            Task {
                agent: "local",
                verify: None,
                repeat: false,
                prompt: "# Task\n\nDo work."
            }
        );
        assert!(Task::parse("repeat: yes\n\nDo work.").is_err());
        assert!(Task::parse("agent: local\nDo work.").is_err());
        Ok(())
    }

    #[test]
    fn runs_in_filename_order_and_records_done_and_failed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init_with_workspace(dir.path().join("room"), Some(dir.path()))?;
        trust::set(&room.workspace(), true)?;
        let backlog = room.path().join("backlog");
        fs::create_dir(&backlog)?;
        fs::write(dir.path().join("project.txt"), "")?;
        fs::write(backlog.join("c.md"), "agent: fake\n\nerror")?;
        fs::write(
            backlog.join("b.md"),
            "agent: fake\nverify: echo failure >&2; exit 1\n\nsecond",
        )?;
        fs::write(
            backlog.join("a.md"),
            "agent: fake\nverify: test -f project.txt && seq 1 50\n\nfirst",
        )?;
        approve(&room, "all", io::sink())?;
        once(&room)?;
        let done = fs::read_to_string(backlog.join("done/a.md"))?;
        assert!(done.contains("reply to first"));
        assert!(done.contains("\n11\n12\n"));
        assert!(!done.contains("\n10\n"));
        assert!(backlog.join("b.md").exists());
        once(&room)?;
        let failed = fs::read_to_string(backlog.join("failed/b.md"))?;
        assert!(failed.contains("reply to second"));
        assert!(failed.contains("\nfailure\n"));
        once(&room)?;
        assert!(fs::read_to_string(backlog.join("failed/c.md"))?.contains("fixture error"));
        let minutes = room.recent_minutes(1)?;
        assert!(minutes.contains("c.md failed"));
        assert_eq!(minutes.lines().count(), 1);
        Ok(())
    }

    #[test]
    fn leaves_unapproved_and_modified_tasks_queued_without_executing_them() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        trust::set(&room.workspace(), true)?;
        let approved = add(&room, "approved", Some("fake"), None, false)?;
        let backlog = room.path().join("backlog");
        let pending = backlog.join("000-pending.md");
        fs::write(
            &pending,
            "agent: fake\nverify: touch ran-manual-verify\n\npending",
        )?;
        assert_eq!(
            list(&room)?,
            [(pending.clone(), false), (approved.clone(), true)]
        );
        once(&room)?;
        assert!(pending.exists() && !approved.exists());
        assert!(!room.path().join("ran-manual-verify").exists());

        let mut shown = Vec::new();
        approve(&room, "000-pending.md", &mut shown)?;
        assert!(String::from_utf8(shown)?.contains("touch ran-manual-verify"));
        fs::write(
            &pending,
            "agent: fake\nverify: touch ran-edited-verify\n\nedited",
        )?;
        assert_eq!(list(&room)?, [(pending.clone(), false)]);
        once(&room)?;
        assert!(pending.exists());
        assert!(!room.path().join("ran-edited-verify").exists());
        approve(&room, "all", io::sink())?;
        once(&room)?;
        assert!(!pending.exists());
        assert!(room.path().join("ran-edited-verify").is_file());
        Ok(())
    }

    #[test]
    fn a_failed_task_does_not_run_its_verify_command() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init_with_workspace(dir.path().join("room"), Some(dir.path()))?;
        trust::set(&room.workspace(), true)?;
        let backlog = room.path().join("backlog");
        fs::create_dir(&backlog)?;
        fs::write(
            backlog.join("a.md"),
            "agent: fake\nverify: touch verify-ran\n\nerror",
        )?;
        approve(&room, "all", io::sink())?;
        once(&room)?;
        assert!(!dir.path().join("verify-ran").exists());
        let failed = fs::read_to_string(backlog.join("failed/a.md"))?;
        assert!(failed.contains("skipped (the task failed)"));
        Ok(())
    }

    #[test]
    fn untrusted_worker_skips_even_an_approved_verify_command() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        add(
            &room,
            "fixture",
            Some("fake"),
            Some("touch verify-ran"),
            false,
        )?;
        once(&room)?;
        assert!(!room.path().join("verify-ran").exists());
        let done = room.path().join("backlog/done");
        let result = fs::read_to_string(fs::read_dir(done)?.next().unwrap()?.path())?;
        assert!(result.contains("skipped (untrusted workspace)"));
        Ok(())
    }

    #[test]
    fn requeues_repeat_at_end_and_uses_one_log() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let backlog = dir.path().join("backlog");
        let first = add(&room, "repeat", Some("fake"), None, true)?;
        let (_, id) = requeue_parts(first.file_name().unwrap().to_str().unwrap()).unwrap();
        let second = backlog.join("later.md");
        fs::write(&second, "agent: fake\n\nsecond")?;
        approve(&room, "later.md", io::sink())?;
        once(&room)?;
        assert!(!first.exists());
        assert_eq!(queued(&backlog)?.into_iter().next(), Some(second));
        once(&room)?;
        once(&room)?;
        assert_eq!(
            fs::read_to_string(backlog.join("log").join(id))?
                .matches("reply to repeat")
                .count(),
            2
        );
        assert_eq!(fs::read_dir(backlog.join("log"))?.count(), 1);
        Ok(())
    }
}
