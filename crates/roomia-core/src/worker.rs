use roomia_platform::fs::FileLock as _;
use std::{
    collections::{HashSet, VecDeque},
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, Write},
    path::{Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;

use crate::{
    access::JobAccess,
    adapter::{Turn, spawn},
    adapters::local::LocalPowerUnavailable,
    room::{Room, atomic_write},
    state::UnlockOnDrop,
    trust,
    workspace::{Access, Workspace},
};

mod approvals;

use approvals::Approval;

const POLL: Duration = Duration::from_secs(60);
const JOB_WAIT_CAP: Duration = Duration::from_secs(3600);

thread_local! {
    // The sync submission path is shared with interactive callers. Only the worker's
    // callback gets a deadline, including the time it spends preparing the call.
    static JOB_DEADLINE: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

fn job_deadline(
    started: Instant,
    max_duration: Option<Duration>,
    job_wait_cap: Duration,
) -> Instant {
    let cap = Instant::now() + job_wait_cap;
    max_duration
        .and_then(|limit| started.checked_add(limit))
        .map_or(cap, |end| end.min(cap))
}

struct RestoreDeadline(Option<Instant>);

impl Drop for RestoreDeadline {
    fn drop(&mut self) {
        JOB_DEADLINE.set(self.0);
    }
}

/// Remaining time for a detached job submitted by this thread's backlog callback.
pub fn job_wait_timeout() -> Option<Duration> {
    JOB_DEADLINE
        .get()
        .map(|deadline| deadline.saturating_duration_since(Instant::now()))
}

const VERIFY_TIMEOUT: Duration = Duration::from_secs(600);
const TIMESTAMP: &str = "%Y%m%dT%H%M%S%9fZ";
/// How long a task waits for the local machine (power, lid, heat) before it fails.
const LOCAL_WAIT_CAP: Duration = Duration::from_secs(24 * 3600);
/// Checks that a documentation draft names only identifiers found in the Rust sources.
pub const DOC_CHECK: &str = "scripts/check-doc.sh";

#[derive(Debug, PartialEq, Eq)]
struct Task<'a> {
    agent: &'a str,
    verify: Option<&'a str>,
    repeat: bool,
    /// `edit:`, `move:` and `read:` headers, one path each (#227).
    edit: Vec<&'a str>,
    moved: Vec<&'a str>,
    read: Vec<&'a str>,
    prompt: &'a str,
}

impl<'a> Task<'a> {
    fn parse(contents: &'a str) -> Result<Self> {
        let mut task = Self {
            agent: "local",
            verify: None,
            repeat: false,
            edit: Vec::new(),
            moved: Vec::new(),
            read: Vec::new(),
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
                "edit" if !value.is_empty() => task.edit.push(value),
                "move" if !value.is_empty() => task.moved.push(value),
                "read" if !value.is_empty() => task.read.push(value),
                "agent" | "verify" | "edit" | "move" | "read" => bail!("{key} must have a value"),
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
    add_declared(room, prompt, agent, verify, repeat, &JobAccess::default())
}

/// [`add`] with the file access the task declares (#227), which a junior or senior agent needs.
pub fn add_declared(
    room: &Room,
    prompt: &str,
    agent: Option<&str>,
    verify: Option<&str>,
    repeat: bool,
    access: &JobAccess,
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
    let lock = roomia_platform::fs::open_dir_lock(&backlog)?;
    lock.lock_file()?;
    let mut contents = format!("agent: {agent}\n");
    if let Some(cmd) = verify {
        contents.push_str(&format!("verify: {cmd}\n"));
    }
    if repeat {
        contents.push_str("repeat: true\n");
    }
    // A declared edit of a shared file is written back as an edit: parsing sorts it again.
    let edit = access.edit.iter().chain(&access.shared);
    for (key, path) in edit
        .map(|path| ("edit", path))
        .chain(access.moved.iter().map(|path| ("move", path)))
        .chain(access.read.iter().map(|path| ("read", path)))
    {
        ensure!(!path.contains(['\n', '\r']), "invalid {key} header");
        contents.push_str(&format!("{key}: {path}\n"));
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

/// The draft a documentation task writes for `module`, such as
/// `crates/roomia-core/src/state.rs` -> `deliverables/docs/core-state.md`.
pub fn doc_output(module: &str) -> Result<String> {
    let path = Path::new(module);
    ensure!(
        path.is_relative()
            && path.extension().is_some_and(|ext| ext == "rs")
            && path
                .components()
                .all(|part| matches!(part, std::path::Component::Normal(_))),
        "module must be a relative path to a .rs file: {module}"
    );
    let name = match module
        .strip_prefix("crates/roomia-")
        .and_then(|rest| rest.split_once("/src/"))
    {
        Some((krate, file)) => format!("{krate}-{file}"),
        None => module.to_owned(),
    };
    let name = name.trim_end_matches(".rs").replace('/', "-");
    ensure!(
        name.bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-.".contains(&byte)),
        "module path must use letters, digits, '_', '-' and '.': {module}"
    );
    Ok(format!("deliverables/docs/{name}.md"))
}

/// Queues the standard documentation task for the local agent, checked by [`DOC_CHECK`].
pub fn add_doc(room: &Room, module: &str) -> Result<PathBuf> {
    let output = doc_output(module)?;
    ensure!(
        room.workspace().join(module).is_file(),
        "no such file in the workspace: {module}"
    );
    let prompt = format!(
        "Read only the file {module}. Document it for a maintainer who is new to the project: \
         its purpose, the public types and functions first, how they fit together, and one short \
         example of a caller. List only items you can quote from the file: every type, function, \
         method, field or constant you put in backticks must appear in {module} exactly as \
         written, and anything you cannot quote stays out. Explain terms a junior would not \
         know; do not guess at behaviour the code does not show. Plain English, under 80 lines. \
         Write the result to {output} in the workspace root and nowhere else. After you finish, \
         {DOC_CHECK} fails the task if a backticked identifier does not exist in the sources."
    );
    let access = JobAccess {
        edit: vec![output.clone()],
        read: vec![module.to_owned()],
        ..JobAccess::default()
    };
    add_declared(
        room,
        &prompt,
        Some("local"),
        Some(&format!("sh {DOC_CHECK} {output}")),
        false,
        &access,
    )
}

/// Workspace-relative paths of tracked Rust modules that still need a draft.
///
/// Runs `git ls-files -z` in the workspace and keeps `.rs` files under `crates/*/src/` and
/// `app/*/src/`. A file is left out when its [`doc_output`] already exists, a queued backlog
/// task already writes that output, its name is `tests.rs` or ends in `_tests.rs`, it sits in
/// a folder named `tests`, or it is under 40 lines. A path [`doc_output`] refuses is skipped.
/// Longest file first, then by path.
pub fn undocumented(room: &Room) -> Result<Vec<String>> {
    let workspace = room.workspace();
    let writing = queued_doc_targets(room)?;
    let mut found = Vec::new();
    for path in tracked_paths(&workspace)? {
        if !documentation_candidate(&path) {
            continue;
        }
        let Ok(output) = doc_output(&path) else {
            continue;
        };
        if writing.contains(&output) || workspace.join(&output).try_exists()? {
            continue;
        }
        let full = workspace.join(&path);
        let bytes = match fs::read(&full) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        let lines = line_count(&bytes);
        if lines < 40 {
            continue;
        }
        found.push((lines, path));
    }
    found.sort_by(|left, right| right.0.cmp(&left.0).then_with(|| left.1.cmp(&right.1)));
    Ok(found.into_iter().map(|(_, path)| path).collect())
}

fn documentation_candidate(path: &str) -> bool {
    let parts: Vec<&str> = path.split('/').collect();
    if parts.len() < 4 || !matches!(parts[0], "crates" | "app") || parts[2] != "src" {
        return false;
    }
    let file = parts[parts.len() - 1];
    file.ends_with(".rs")
        && file != "tests.rs"
        && !file.ends_with("_tests.rs")
        && !parts[..parts.len() - 1].contains(&"tests")
}

fn line_count(bytes: &[u8]) -> usize {
    if bytes.is_empty() {
        return 0;
    }
    let newlines = bytes.iter().filter(|byte| **byte == b'\n').count();
    if bytes.last() == Some(&b'\n') {
        newlines
    } else {
        newlines + 1
    }
}

fn tracked_paths(workspace: &Path) -> Result<Vec<String>> {
    let output = roomia_platform::programs::git()
        .args(["ls-files", "-z"])
        .current_dir(workspace)
        .output()
        .with_context(|| format!("git ls-files in {}", workspace.display()))?;
    ensure!(
        output.status.success(),
        "git ls-files failed in {}: {}",
        workspace.display(),
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let mut paths = Vec::new();
    for chunk in output.stdout.split(|byte| *byte == 0) {
        if chunk.is_empty() {
            continue;
        }
        let Ok(path) = String::from_utf8(chunk.to_vec()) else {
            continue;
        };
        paths.push(path.replace('\\', "/"));
    }
    Ok(paths)
}

fn queued_doc_targets(room: &Room) -> Result<HashSet<String>> {
    let mut targets = HashSet::new();
    for path in queued(&room.path().join("backlog"))? {
        let text = fs::read_to_string(&path)?;
        for token in text.split_whitespace() {
            if token.starts_with("deliverables/docs/") && token.ends_with(".md") {
                targets.insert(token.to_owned());
            }
        }
    }
    Ok(targets)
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

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub running: bool,
    pub queued: usize,
}

/// Current worker/backlog status, kept cheap for leader briefings.
pub fn status(room: &Room) -> Result<Status> {
    let backlog = room.path().join("backlog");
    let queued = queued(&backlog)?.len();
    let running = match File::open(backlog.join(".worker.lock")) {
        Ok(file) => worker_lock_held(&file)?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        Err(error) => return Err(error.into()),
    };
    Ok(Status { running, queued })
}

#[cfg(target_os = "linux")]
fn worker_lock_held(file: &File) -> Result<bool> {
    if crate::state::ofd_lock_held(file)? {
        return Ok(true);
    }
    // Older workers hold only a BSD flock. Check the kernel's lock table without taking one.
    Ok(roomia_platform::lock::flock_listed(file)?)
}

#[cfg(not(target_os = "linux"))]
fn worker_lock_held(file: &File) -> Result<bool> {
    match file.try_lock_file_shared() {
        Ok(()) => {
            file.unlock_file()?;
            Ok(false)
        }
        Err(std::fs::TryLockError::WouldBlock) => Ok(true),
        Err(error) => Err(error.into()),
    }
}

/// Why a queued task is waiting, for example for the local machine to be plugged in.
pub fn waiting(room: &Room, task: &Path) -> Result<Option<String>> {
    let Some(name) = task.file_name() else {
        return Ok(None);
    };
    let file = room.path().join("backlog/waiting").join(name);
    match fs::read_to_string(file) {
        Ok(text) => {
            let (since, reason) = text.split_once('\n').unwrap_or((&text, ""));
            Ok(Some(format!("waiting since {since}: {}", reason.trim())))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Records that `name` waits for the local machine. Returns how long it has waited once that
/// reaches `cap`, so the task fails instead of waiting forever.
fn wait_local(backlog: &Path, name: &OsStr, reason: &str, cap: Duration) -> Result<Option<String>> {
    let file = backlog.join("waiting").join(name);
    let now = Utc::now();
    let since = fs::read_to_string(&file).ok().and_then(|text| {
        let since = text.lines().next()?;
        chrono::DateTime::parse_from_rfc3339(since).ok()
    });
    let since = since.map_or(now, |since| since.with_timezone(&Utc));
    let waited = (now - since).to_std().unwrap_or_default();
    if waited >= cap {
        let _ = fs::remove_file(&file);
        return Ok(Some(format!("{:.1} h", waited.as_secs_f64() / 3600.0)));
    }
    let record = format!("{}\n{reason}\n", since.to_rfc3339());
    if fs::read_to_string(&file).ok().as_deref() != Some(record.as_str()) {
        eprintln!("{}: waiting: {reason}", name.to_string_lossy());
        atomic_write(&file, record.as_bytes())?;
    }
    Ok(None)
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
    let lock = roomia_platform::fs::open_dir_lock(&backlog)?;
    lock.lock_file()?;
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

    let lock = roomia_platform::fs::open_dir_lock(&backlog)?;
    lock.lock_file()?;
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
    call: impl Fn(&str, &str, Option<JobAccess>) -> Result<(String, Result<Turn>)>,
) -> Result<()> {
    run_capped(
        room,
        once,
        max_duration,
        stop,
        call,
        LOCAL_WAIT_CAP,
        JOB_WAIT_CAP,
    )
}

fn run_capped(
    room: &Room,
    once: bool,
    max_duration: Option<Duration>,
    stop: impl Fn() -> bool,
    call: impl Fn(&str, &str, Option<JobAccess>) -> Result<(String, Result<Turn>)>,
    local_wait_cap: Duration,
    job_wait_cap: Duration,
) -> Result<()> {
    let backlog = room.path().join("backlog");
    for dir in ["done", "failed", "log", "waiting"] {
        fs::create_dir_all(backlog.join(dir))?;
    }
    let lock = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(backlog.join(".worker.lock"))?;
    let _worker_lock = lock_worker(lock)?;
    if !trust::is_trusted(room)? {
        eprintln!("{}; ignoring backlog.verify", trust::user_notice(room));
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
                let call = |agent: &str, prompt: &str, access| {
                    let deadline = job_deadline(started, max_duration, job_wait_cap);
                    let _restore = RestoreDeadline(JOB_DEADLINE.replace(Some(deadline)));
                    call(agent, prompt, access)
                };
                let ran = run_task(
                    room,
                    &backlog,
                    &approval_file,
                    &path,
                    &content,
                    &call,
                    local_wait_cap,
                )?;
                if once {
                    // A task waiting for the local machine stays queued for the next run.
                    break;
                }
                if ran {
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
    Ok(())
}

struct WorkerLock(File);

impl Drop for WorkerLock {
    fn drop(&mut self) {
        // A concurrent fork can retain the file description. Clear the status lock
        // before releasing the flock that allows the next worker to start.
        #[cfg(target_os = "linux")]
        {
            use nix::{
                fcntl::{FcntlArg, fcntl},
                libc,
            };

            let mut request = crate::state::exclusive_lock_request();
            request.l_type = libc::F_UNLCK as _;
            let _ = fcntl(&self.0, FcntlArg::F_OFD_SETLK(&request));
        }
        let _ = self.0.unlock_file();
    }
}

fn lock_worker(file: File) -> Result<WorkerLock> {
    file.try_lock_file()
        .context("could not acquire room worker lock")?;
    let lock = WorkerLock(file);
    #[cfg(target_os = "linux")]
    {
        use nix::fcntl::{FcntlArg, fcntl};

        // Keep the flock for mutual exclusion with workers started by older binaries.
        fcntl(
            &lock.0,
            FcntlArg::F_OFD_SETLK(&crate::state::exclusive_lock_request()),
        )
        .context("could not acquire room worker status lock")?;
    }
    Ok(lock)
}

fn run_task(
    room: &Room,
    backlog: &Path,
    approval_file: &Path,
    path: &Path,
    contents: &[u8],
    call: &impl Fn(&str, &str, Option<JobAccess>) -> Result<(String, Result<Turn>)>,
    local_wait_cap: Duration,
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
            let mut reply = (|| {
                ensure!(!task.prompt.is_empty(), "task must have a prompt");
                let owned = |paths: &[&str]| -> Vec<String> {
                    paths.iter().map(|path| (*path).to_owned()).collect()
                };
                let access = JobAccess::declare(
                    room.workspace().as_path(),
                    owned(&task.edit),
                    owned(&task.moved),
                    owned(&task.read),
                )?;
                let (resolved, result) = call(task.agent, task.prompt, access)?;
                agent = resolved;
                let turn = result?;
                merge_blocked = turn.worktree_merge_blocked;
                if merge_blocked {
                    bail!("{}\n\n{}", turn.text, turn.warning.unwrap_or_default());
                }
                Ok(turn.text)
            })();
            if let Err(error) = &reply
                && error.is::<LocalPowerUnavailable>()
            {
                let reason = format!("{error:#}");
                match wait_local(backlog, name, &reason, local_wait_cap)? {
                    None => return Ok(false),
                    Some(waited) => {
                        reply = Err(anyhow::anyhow!(
                            "gave up after waiting {waited} for the local machine: {reason}"
                        ));
                    }
                }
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
    let lock = roomia_platform::fs::open_dir_lock(backlog)?;
    lock.lock_file()?;
    match fs::remove_file(backlog.join("waiting").join(name)) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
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
    let mut cmd = roomia_platform::shell::posix();
    // Merge streams before executing so the output tail keeps its original order.
    cmd.arg("-c")
        .arg(format!("exec 2>&1\n{script}"))
        .current_dir(room.workspace());
    // The script runs files an agent may just have edited: it gets the same environment as the
    // room's tests, never the caller's credentials.
    // And the room's own test variables (`[tests] env`), as merge tests get them.
    if let Ok(policy) = crate::call_policy::RoomPolicy::load(room.path()) {
        cmd.envs(&policy.tests.env);
    }
    crate::test_runner::restrict_build_env(&mut cmd);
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
    use crate::{adapter::Adapter, quota::Quota};
    use std::process::Command;

    #[test]
    fn worker_status_reads_the_lock_through_a_read_only_descriptor() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(".worker.lock");
        let file = File::create(&path)?;
        let probe = File::open(&path)?;
        assert!(!worker_lock_held(&probe)?);
        // A duplicate keeps the same open file description alive, like a child before exec.
        let inherited = file.try_clone()?;
        let worker = lock_worker(file)?;
        assert!(worker_lock_held(&probe)?);
        assert!(matches!(
            File::open(&path)?.try_lock_file(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(worker);
        assert!(!worker_lock_held(&probe)?);
        let next_worker = lock_worker(OpenOptions::new().write(true).open(&path)?)?;
        assert!(worker_lock_held(&probe)?);
        drop(inherited);
        drop(next_worker);
        Ok(())
    }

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
                verification_denials: Vec::new(),
                worktree_merge_blocked: false,
                cost_note: None,
                check: None,
                shell_commands: None,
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
            |agent, prompt, _| {
                assert_eq!(agent, "fake");
                Ok((agent.into(), Fake.call(room, prompt)))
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
                edit: Vec::new(),
                moved: Vec::new(),
                read: Vec::new(),
                prompt: "# Task"
            }
        );
        assert_eq!(
            Task::parse("# Task\n\nDo work.")?,
            Task {
                agent: "local",
                verify: None,
                repeat: false,
                edit: Vec::new(),
                moved: Vec::new(),
                read: Vec::new(),
                prompt: "# Task\n\nDo work."
            }
        );
        let declared = Task::parse("agent: codex\nedit: a.rs\nedit: b/\nread: c\n\nDo work.")?;
        assert_eq!(declared.edit, ["a.rs", "b/"]);
        assert_eq!(declared.read, ["c"]);
        assert!(declared.moved.is_empty());
        assert!(Task::parse("edit:\n\nDo work.").is_err());
        assert!(Task::parse("repeat: yes\n\nDo work.").is_err());
        assert!(Task::parse("agent: local\nDo work.").is_err());
        Ok(())
    }

    #[test]
    fn worker_wait_cannot_extend_max_hours() {
        let started = Instant::now();
        let limit = Duration::from_secs(10);
        assert_eq!(
            job_deadline(started, Some(limit), JOB_WAIT_CAP),
            started + limit
        );
    }

    #[test]
    fn worker_leaves_a_timed_out_job_running_and_takes_the_next_task() -> Result<()> {
        use crate::{adapter::Config, jobs::Jobs};
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let backlog = room.path().join("backlog");
        fs::create_dir(&backlog)?;
        fs::write(backlog.join("a.md"), "agent: fake\n\nfirst")?;
        fs::write(backlog.join("b.md"), "agent: fake\n\nsecond")?;
        approve(&room, "all", io::sink())?;
        let jobs = Jobs::new(&room);
        let limit = Duration::from_secs(10);
        jobs.run_sync(
            "codex",
            &Config::default(),
            "pending",
            |id| {
                let selector = format!("id {id}");
                run_capped(
                    &room,
                    false,
                    Some(limit),
                    || backlog.join("done/b.md").exists(),
                    |agent, prompt, _| {
                        let timeout = job_wait_timeout().context("worker deadline")?;
                        assert_eq!(timeout, Duration::ZERO);
                        if prompt == "first" {
                            let error = jobs.wait_finish(&selector, Some(timeout)).unwrap_err();
                            return Ok((agent.into(), Err(error)));
                        }
                        Ok((agent.into(), Fake.call(&room, prompt)))
                    },
                    LOCAL_WAIT_CAP,
                    Duration::ZERO,
                )?;
                assert_eq!(job_wait_timeout(), None);
                assert!(fs::read_to_string(backlog.join("failed/a.md"))?.contains("still pending"));
                assert!(backlog.join("done/b.md").exists());
                let status = jobs.status(Some(&selector))?;
                assert_eq!(status["status"], "running");
                assert!(status["seen_at"].is_null());
                Ok(())
            },
            |_| serde_json::json!({"text":"done"}),
        )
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

    type Reply = Box<dyn Fn(&Room) -> Result<String>>;

    /// An adapter whose reply is computed by a closure, for local-agent fixtures.
    struct Scripted(Reply);

    impl Adapter for Scripted {
        fn name(&self) -> &str {
            "local"
        }
        fn call(&self, room: &Room, prompt: &str) -> Result<Turn> {
            let mut turn = Fake.call(room, prompt)?;
            turn.text = (self.0)(room)?;
            Ok(turn)
        }
        fn interactive_cmd(&self, _: &Room) -> Option<Command> {
            None
        }
        fn quota(&self, _: &Room) -> Quota {
            unreachable!()
        }
    }

    fn run_local(
        room: &Room,
        cap: Duration,
        reply: impl Fn(&Room) -> Result<String> + Clone + 'static,
    ) -> Result<()> {
        run_capped(
            room,
            true,
            None,
            || false,
            |agent, prompt, _| {
                assert_eq!(agent, "local");
                Ok((
                    agent.into(),
                    Scripted(Box::new(reply.clone())).call(room, prompt),
                ))
            },
            cap,
            JOB_WAIT_CAP,
        )
    }

    #[test]
    fn a_local_task_waits_for_the_machine_and_fails_after_the_cap() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        let task = add(&room, "summarise", None, None, false)?;
        let unplugged = |_: &Room| -> Result<String> { Err(LocalPowerUnavailable.into()) };
        // A guard that refuses keeps the task queued and says why, instead of failing it.
        run_local(&room, LOCAL_WAIT_CAP, unplugged)?;
        run_local(&room, LOCAL_WAIT_CAP, unplugged)?;
        assert!(task.exists());
        let reason = waiting(&room, &task)?.context("task should be waiting")?;
        assert!(reason.contains("local model unavailable"), "{reason}");
        let failed = room.path().join("backlog/failed");
        assert_eq!(fs::read_dir(&failed)?.count(), 0);

        // Past the cap the task fails with the reason.
        run_local(&room, Duration::ZERO, unplugged)?;
        assert!(!task.exists());
        assert_eq!(waiting(&room, &task)?, None);
        let result = fs::read_to_string(failed.join(task.file_name().unwrap()))?;
        assert!(result.contains("gave up after waiting"), "{result}");

        // Once the machine allows it, a waiting task runs and stops showing as waiting.
        let later = add(&room, "later", None, None, false)?;
        run_local(&room, LOCAL_WAIT_CAP, unplugged)?;
        assert!(waiting(&room, &later)?.is_some());
        run_local(&room, LOCAL_WAIT_CAP, |_| Ok("plugged in".into()))?;
        assert_eq!(waiting(&room, &later)?, None);
        let done = room
            .path()
            .join("backlog/done")
            .join(later.file_name().unwrap());
        assert!(fs::read_to_string(done)?.contains("plugged in"));
        Ok(())
    }

    #[test]
    fn names_doc_drafts_after_the_crate_and_module() -> Result<()> {
        assert_eq!(
            doc_output("crates/roomia-core/src/state.rs")?,
            "deliverables/docs/core-state.md"
        );
        assert_eq!(
            doc_output("crates/roomia-core/src/adapters/local.rs")?,
            "deliverables/docs/core-adapters-local.md"
        );
        assert_eq!(
            doc_output("crates/roomia-cli/src/main.rs")?,
            "deliverables/docs/cli-main.md"
        );
        for bad in ["/etc/passwd.rs", "../x.rs", "crates/a.md", "crates/a b.rs"] {
            assert!(doc_output(bad).is_err(), "{bad}");
        }
        Ok(())
    }

    const CHECK_DOC: &str = include_str!("../../../scripts/check-doc.sh");

    fn doc_fixture(dir: &Path) -> Result<()> {
        let src = dir.join("crates/roomia-core/src");
        fs::create_dir_all(&src)?;
        fs::write(
            src.join("state.rs"),
            "pub struct RoomState;\nimpl RoomState {\n    pub fn open_room() {}\n}\n",
        )?;
        fs::create_dir_all(dir.join("scripts"))?;
        fs::write(dir.join(DOC_CHECK), CHECK_DOC)?;
        fs::create_dir_all(dir.join("deliverables/docs"))?;
        Ok(())
    }

    #[test]
    fn check_doc_fails_invented_identifiers_and_passes_faithful_drafts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        doc_fixture(dir.path())?;
        let check = |draft: &str| -> Result<(bool, String)> {
            let output = roomia_platform::shell::posix()
                .arg(DOC_CHECK)
                .arg(draft)
                .current_dir(dir.path())
                .output()?;
            Ok((
                output.status.success(),
                String::from_utf8_lossy(&output.stdout).into_owned(),
            ))
        };
        let docs = dir.path().join("deliverables/docs");
        fs::write(
            docs.join("good.md"),
            "`RoomState::open_room` opens it; see `RoomState` and `fn`.\n",
        )?;
        fs::write(
            docs.join("bad.md"),
            "`RoomState` has `close_room` and `Registry::lookup_agent`.\n",
        )?;
        let (passed, output) = check("deliverables/docs/good.md")?;
        assert!(passed, "{output}");
        let (passed, output) = check("deliverables/docs/bad.md")?;
        assert!(!passed);
        assert!(output.contains("missing: close_room"), "{output}");
        assert!(output.contains("missing: lookup_agent"), "{output}");
        assert!(!output.contains("missing: RoomState"), "{output}");
        assert!(!check("deliverables/docs/absent.md")?.0);
        Ok(())
    }

    #[test]
    fn a_doc_task_fails_when_its_draft_names_an_invented_identifier() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init_with_workspace(dir.path().join("room"), Some(dir.path()))?;
        trust::set(&room.workspace(), true)?;
        doc_fixture(dir.path())?;
        assert!(add_doc(&room, "crates/roomia-core/src/missing.rs").is_err());
        let draft = |text: &'static str| {
            move |room: &Room| -> Result<String> {
                fs::write(
                    room.workspace().join("deliverables/docs/core-state.md"),
                    text,
                )?;
                Ok("written".into())
            }
        };

        let invented = add_doc(&room, "crates/roomia-core/src/state.rs")?;
        let task = fs::read_to_string(&invented)?;
        assert!(task.starts_with(
            "agent: local\nverify: sh scripts/check-doc.sh deliverables/docs/core-state.md\n"
        ));
        assert!(task.contains("List only items you can quote from the file"));
        run_local(&room, LOCAL_WAIT_CAP, draft("`RoomState::lookup_agent`"))?;
        let name = invented.file_name().unwrap();
        let failed = fs::read_to_string(room.path().join("backlog/failed").join(name))?;
        assert!(failed.contains("missing: lookup_agent"), "{failed}");

        let faithful = add_doc(&room, "crates/roomia-core/src/state.rs")?;
        run_local(&room, LOCAL_WAIT_CAP, draft("`RoomState::open_room`"))?;
        let name = faithful.file_name().unwrap();
        assert!(room.path().join("backlog/done").join(name).is_file());
        Ok(())
    }

    #[test]
    fn undocumented_leaves_out_drafts_queued_and_tests_and_orders_by_length() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let workspace = dir.path();
        let room = Room::init_with_workspace(workspace.join("room"), Some(workspace))?;
        doc_fixture(workspace)?;
        let write = |rel: &str, lines: usize| -> Result<()> {
            let path = workspace.join(rel);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut text = String::new();
            for index in 0..lines {
                text.push_str(&format!("pub fn item_{index}() {{}}\n"));
            }
            fs::write(path, text)?;
            Ok(())
        };
        write("crates/roomia-core/src/zeta.rs", 80)?;
        write("crates/roomia-core/src/alpha.rs", 40)?;
        write("crates/roomia-core/src/mid.rs", 40)?;
        write("crates/roomia-core/src/drafted.rs", 100)?;
        write("crates/roomia-core/src/queued.rs", 90)?;
        write("crates/roomia-core/src/tests.rs", 70)?;
        write("crates/roomia-core/src/foo_tests.rs", 70)?;
        write("crates/roomia-core/src/tests/hidden.rs", 70)?;
        write("crates/roomia-core/src/tiny.rs", 39)?;
        write("crates/roomia-core/src/bad name.rs", 50)?;
        write("app/ui/src/view.rs", 55)?;
        write("top.rs", 120)?;
        let git = |args: &[&str]| -> Result<()> {
            let output = crate::test_git(workspace).args(args).output()?;
            ensure!(
                output.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            Ok(())
        };
        git(&["init"])?;
        git(&["add", "-A"])?;
        write("crates/roomia-core/src/untracked.rs", 200)?;
        fs::write(
            workspace.join(doc_output("crates/roomia-core/src/drafted.rs")?),
            "draft\n",
        )?;
        add_doc(&room, "crates/roomia-core/src/queued.rs")?;

        assert_eq!(
            undocumented(&room)?,
            vec![
                "crates/roomia-core/src/zeta.rs".to_owned(),
                "app/ui/src/view.rs".to_owned(),
                "crates/roomia-core/src/alpha.rs".to_owned(),
                "crates/roomia-core/src/mid.rs".to_owned(),
            ]
        );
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

    #[test]
    fn reports_queued_count_and_running_lock() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let room = Room::init(dir.path())?;
        add(&room, "queued", Some("fake"), None, false)?;
        assert_eq!(
            status(&room)?,
            Status {
                running: false,
                queued: 1
            }
        );

        let backlog = room.path().join("backlog");
        let lock = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(backlog.join(".worker.lock"))?;
        let worker = lock_worker(lock)?;
        assert_eq!(
            status(&room)?,
            Status {
                running: true,
                queued: 1
            }
        );
        drop(worker);
        Ok(())
    }
}
