use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{self, IsTerminal, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use chrono::Utc;
use roomia_core::{
    chat::{
        ChatItem, ChatKind, ChatParseState, CommandStatus, FileOp, detect_family, finish,
        parse_line,
    },
    jobs::{Dismissal, Jobs, Status as JobStatus, redact_secrets},
    leaders::new_run_id,
    registry::RoomPaths,
    room::Room,
    thread::{Author, OperationId, Thread, ThreadId, TurnId},
    trust,
    view::RoomsIndex,
};
use roomia_platform::fs::open_nofollow;

use super::{
    args::{JobsAction, PlanAction, WaitUntil},
    common::{can_delegate, human_command},
    rooms::{cli_trust_notice, room_name},
};
use crate::{calls, cost, plan, providers};

/// What `roomia check` prints, and its exit code: 0 passed, 1 failed, 2 did not run.
fn check_text(run: roomia_core::check::CheckRun) -> (String, i32) {
    use roomia_core::check::CheckRun;
    match run {
        CheckRun::Passed {
            on_retry: false,
            commands,
            ..
        } => (
            format!(
                "Check passed ({commands} command{}).",
                if commands == 1 { "" } else { "s" }
            ),
            0,
        ),
        CheckRun::Passed { on_retry: true, .. } => (
            "Check passed on the retry: a command failed once and then passed (possibly a flaky \
             test)."
                .into(),
            0,
        ),
        CheckRun::Failed { digest } => (format!("Check failed.\n{digest}"), 1),
        CheckRun::TimedOut { digest } => (format!("Check timed out.\n{digest}"), 1),
        CheckRun::Skipped(reason) => (format!("Check did not run: {reason}"), 2),
        CheckRun::Killed(reason) => (format!("Check did not finish: {reason}"), 2),
    }
}

/// [`check_text`] followed by one line per configured command the plan left out.
fn check_report(
    (run, covered): (
        roomia_core::check::CheckRun,
        Vec<roomia_core::test_runner::CoveredCmd>,
    ),
) -> (String, i32) {
    let (mut text, code) = check_text(run);
    for skipped in covered {
        text.push('\n');
        text.push_str(&skipped.line());
    }
    (text, code)
}

pub(crate) fn estimates_table(room_path: &Path) -> Result<()> {
    print!(
        "{}",
        roomia_core::estimates::table(Room::open(room_path)?.path())
    );
    Ok(())
}

pub(crate) fn estimates_backtest(room_path: &Path) -> Result<()> {
    print!(
        "{}",
        roomia_core::estimates_backtest::run(Room::open(room_path)?.path())
    );
    Ok(())
}

pub(crate) fn cost_command(
    since: Option<Duration>,
    by: Option<cost::CostBy>,
    all_rooms: bool,
    room_path: &Path,
) -> Result<()> {
    if all_rooms {
        let by = cost::CostBy::across_rooms(by)?;
        print!("{}", cost::all_rooms_table(&registered_rooms()?, by));
    } else {
        let by = cost::CostBy::in_room(by)?;
        print!("{}", cost::table(&Room::open(room_path)?, since, by)?);
    }
    Ok(())
}

/// The name and folder of every room `roomia rooms` lists; rooms of one name add their folder.
fn registered_rooms() -> Result<Vec<(String, PathBuf)>> {
    let index = RoomsIndex::read_located(false, &RoomPaths::read())?;
    let names: Vec<_> = index.rooms.iter().map(room_name).collect();
    Ok(index
        .rooms
        .into_iter()
        .zip(&names)
        .map(|(entry, name)| {
            let shared = names.iter().filter(|other| *other == name).count() > 1;
            let name = if shared {
                format!("{name} · {}", entry.room.display())
            } else {
                name.clone()
            };
            (name, entry.room)
        })
        .collect())
}

pub(crate) fn jobs_command(
    json: bool,
    wait_finish: Option<String>,
    provisional: bool,
    timeout: Option<Duration>,
    room_path: &Path,
) -> Result<()> {
    let room = Room::open(room_path)?;
    let jobs = Jobs::new(&room);
    // Not from a called agent: `[merge] unanswered_review` is the leader's and the user's.
    if human_command().is_ok()
        && let Err(error) = jobs.answer_unanswered(&room, chrono::Utc::now(), None)
    {
        eprintln!("roomia: unanswered reviews were left waiting: {error:#}");
    }
    if let Some(id) = wait_finish {
        let reply = if provisional {
            jobs.wait_provisional(&id, timeout)?
        } else {
            jobs.wait_finish(&id, timeout)?
        };
        println!("{reply}");
    } else if json {
        let mut status = jobs.status(None)?;
        if let Some(owed) = jobs.owed() {
            status["owed"] = owed.into();
        }
        println!("{status}");
    } else {
        for job in jobs.overview()? {
            let suffix = |key: &str| {
                job[key]
                    .as_str()
                    .map_or_else(String::new, |text| format!(" · {text}"))
            };
            println!(
                "{}  {}  {}{}{}",
                job["label"].as_str().unwrap_or_default(),
                job["agent"].as_str().unwrap_or_default(),
                job["task"].as_str().unwrap_or_default(),
                suffix("phase"),
                suffix("auto_review")
            );
            // C13: the full ask of a job stopped at a limit, indented under its line.
            if let Some(message) = job["message"].as_str() {
                for line in message.lines() {
                    println!("    {line}");
                }
            }
        }
        if let Some(owed) = jobs.owed() {
            println!("owed: {owed}");
        }
    }
    Ok(())
}

/// Parse an author string into an Author enum.
fn parse_author(author: &str) -> Result<Author> {
    match author.to_lowercase().as_str() {
        "person" => Ok(Author::Person),
        "leader" => Ok(Author::Leader),
        "agent" => Ok(Author::Agent),
        "roomia" => Ok(Author::Roomia),
        other => anyhow::bail!("invalid author {other}: must be person, leader, agent, or roomia"),
    }
}

fn reply_to_job(
    room: &Room,
    thread: &str,
    message: &str,
    operation: Option<String>,
    author: Author,
    strict: bool,
) -> Result<serde_json::Value> {
    let operation = OperationId::new(operation.unwrap_or_else(new_run_id))?;
    let mut receipt = Jobs::new(room)
        .send_conversation_turn(room, thread, operation.clone(), author, message, strict)
        .with_context(|| {
            format!(
                "no delivery receipt for reply to {thread} (if retrying, reuse operation ID {:?} with --operation)",
                operation.as_str()
            )
        })?;
    receipt["operation"] = operation.as_str().into();
    Ok(receipt)
}

/// Handle `roomia jobs <action>` subcommands.
/// `list_json` is `--json` given before the subcommand (`roomia jobs --json status ID`).
pub(crate) fn jobs_action_command(
    action: JobsAction,
    list_json: bool,
    room_path: &Path,
) -> Result<()> {
    let room = Room::open(room_path)?;
    match action {
        JobsAction::Reply {
            thread,
            message,
            operation,
            author,
            strict,
        } => {
            let receipt = reply_to_job(
                &room,
                &thread,
                &message,
                operation,
                parse_author(&author)?,
                strict,
            )?;
            println!("{}", serde_json::to_string(&receipt)?);
        }
        JobsAction::Status { thread, json } => {
            let thread_id = ThreadId::new(thread.clone())?;
            let thread_opt = Thread::load(room.path(), &thread_id)?;
            if json || list_json {
                let value =
                    thread_opt.map_or(serde_json::json!({"thread": thread, "turns": []}), |t| {
                        serde_json::json!({
                            "thread": t.id.as_str(),
                            "created": t.created.to_rfc3339(),
                            "turns": t.turns.iter().map(|turn| serde_json::json!({
                                "id": turn.id.0,
                                "operation": turn.operation.as_str(),
                                "author": turn.author,
                                "text": turn.text,
                                "state": turn.state,
                                "strict": turn.strict,
                                "created": turn.created.to_rfc3339(),
                                "job": turn.job,
                                "error": turn.error,
                            })).collect::<Vec<_>>(),
                        })
                    });
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                if let Some(thread) = thread_opt {
                    println!(
                        "Thread: {} (created: {})",
                        thread.id,
                        thread.created.to_rfc3339()
                    );
                    for turn in &thread.turns {
                        let author_str: String = turn.author.clone().into();
                        let state_str: String = turn.state.clone().into();
                        println!(
                            "  Turn {} [{}] {}: {}",
                            turn.id.0,
                            state_str,
                            author_str,
                            turn.text.chars().take(80).collect::<String>()
                        );
                        if let Some(error) = &turn.error {
                            println!("    error: {error}");
                        }
                    }
                } else {
                    println!("Thread {} not found.", thread);
                }
            }
        }
        JobsAction::Cancel { thread, turn } => {
            let turn_id = TurnId(turn);
            // Use Jobs::cancel_turn which handles both queued and running turns for conversation threads.
            let result = Jobs::new(&room).cancel_turn(&thread, turn_id)?;
            println!("{}", result);
        }
    }
    Ok(())
}

pub(crate) fn job_command(
    id: String,
    target: Option<String>,
    more: Vec<String>,
    timeout: Option<Duration>,
    until: Option<WaitUntil>,
    (recover, json, follow, raw): (bool, bool, bool, bool),
    room_path: &Path,
) -> Result<()> {
    let room = Room::open(room_path)?;
    let jobs = Jobs::new(&room);
    anyhow::ensure!(
        !(follow || raw) || id == "log",
        "--follow and --raw require job log"
    );
    if recover {
        anyhow::ensure!(
            !matches!(id.as_str(), "cancel" | "wait" | "log" | "dismiss"),
            "--recover takes a job id: roomia job ID --recover"
        );
        let id = jobs.resolve_job_id(&id)?;
        let steps = roomia_core::workspace::recovery_for(&room, &id)
            .with_context(|| format!("job {id} has no kept checkout to recover"))?;
        println!("{steps}");
        return Ok(());
    }
    anyhow::ensure!(
        timeout.is_none() || id == "wait",
        "--timeout requires job wait"
    );
    anyhow::ensure!(
        (until.is_none() && more.is_empty()) || id == "wait",
        "several job ids and --until require job wait"
    );
    let terminal = !json && io::stdout().is_terminal();
    match id.as_str() {
        "cancel" => println!(
            "{}",
            jobs.cancel(
                target
                    .as_deref()
                    .context("missing job id to cancel (or pass --all)")?
            )?
        ),
        "log" => {
            let selector = target.as_deref().context("missing job id to print")?;
            print_log(&room, selector, follow, raw, &mut io::stdout().lock())?;
        }
        "dismiss" => {
            human_command()?;
            let selector = target.as_deref().context("missing job id to dismiss")?;
            // Resolved as `job ID` does, so a finished chair gets the same hint.
            let status = jobs.status(Some(selector))?;
            let id = status["id"].as_str().context("missing job id")?;
            calls::close_unchanged(&room, &jobs, id)?;
            println!(
                "{}",
                jobs.dismiss_as(&format!("id {id}"), Dismissal::Chair)?
            );
        }
        "wait" => {
            let first = target.as_deref().context("missing job id to wait for")?;
            let result = if more.is_empty() {
                jobs.wait(first, timeout)
            } else {
                let ids: Vec<&str> = std::iter::once(first)
                    .chain(more.iter().map(String::as_str))
                    .collect();
                let all = until == Some(WaitUntil::All);
                jobs.wait_many(&ids, all, timeout)
            };
            match result {
                Ok(value) if terminal => println!("{}", wait_text(&value, &room)),
                Ok(value) => println!("{value}"),
                Err(error) if terminal && io::stderr().is_terminal() => {
                    return Err(super::call::cli_error(error, "AGENT", true));
                }
                Err(error) => return Err(error),
            }
        }
        _ => {
            anyhow::ensure!(target.is_none(), "unexpected second job id");
            let mut status = jobs.status(Some(&id))?;
            if status["status"] == "done" {
                let id = status["id"].as_str().context("missing job id")?;
                status["result"] = jobs.result(&format!("id {id}"))?;
            }
            if !terminal {
                println!("{status}");
            } else {
                println!("{}", job_text(&status, &room));
            }
        }
    }
    Ok(())
}

/// How often `job log --follow` looks for more.
const FOLLOW_EVERY: Duration = Duration::from_millis(250);

/// `roomia job log`: the job's conversation as the app's chair chat reads it, or with `raw` the
/// file as it is. With `follow` it goes on until the job ends.
fn print_log(
    room: &Room,
    selector: &str,
    follow: bool,
    raw: bool,
    out: &mut impl Write,
) -> Result<()> {
    let jobs = Jobs::new(room);
    let id = jobs.resolve_job_id(selector)?;
    let path = roomia_core::view::job_file(room, &id, "log")?;
    if !follow {
        // Refused here when the job has no log.
        jobs.log_file(&format!("id {id}"))?;
    }
    let mut tail = LogTail::default();
    let mut chat = None;
    let mut first = true;
    loop {
        // The status is read before the log, so nothing written before the job ended is missed.
        let job = roomia_core::view::job_view(room, &id, Utc::now())?;
        let ended = !job.status.pending();
        if raw {
            tail.read(&path, |bytes, _| Ok(out.write_all(bytes)?))?;
        } else {
            let chat = chat.get_or_insert_with(|| Conversation::new(&job.agent, &id));
            let entry = roomia_core::view::session_history(room, &id)?
                .into_iter()
                .find(|entry| entry.job_id == id);
            if let Some(entry) = &entry {
                chat.task(&entry.task, out)?;
                chat.revisions = entry.revisions.clone();
            }
            let turns = Thread::load(room.path(), &ThreadId::new(id.as_str())?)?
                .map_or_else(Vec::new, |thread| thread.turns);
            // While following, a new prompt goes before the reply the log gives to it.
            if !first {
                chat.turns(&turns, false, out)?;
            }
            tail.read(&path, |bytes, offset| {
                // A line still being written waits for its end.
                chat.bytes(bytes, offset, out)
            })?;
            if ended || !follow {
                chat.end_of_log(ended, out)?;
            }
            chat.turns(&turns, true, out)?;
            if ended {
                chat.end_of_job(room, &job, out)?;
            }
        }
        out.flush()?;
        if ended || !follow {
            break;
        }
        first = false;
        std::thread::sleep(FOLLOW_EVERY);
    }
    // A job that ended without ever writing a log.
    if follow {
        jobs.log_file(&format!("id {id}"))?;
    }
    Ok(())
}

/// How far a log has been read.
#[derive(Default)]
struct LogTail {
    offset: u64,
}

impl LogTail {
    /// Passes what was appended since the last call to `take`, with its offset in the file. A
    /// file not written yet gives nothing; one that shrank is read from its start.
    fn read(&mut self, path: &Path, mut take: impl FnMut(&[u8], u64) -> Result<()>) -> Result<()> {
        let reading = || format!("reading {}", path.display());
        let mut file = match open_nofollow(path, fs::OpenOptions::new().read(true)) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error).with_context(reading),
        };
        let len = file.metadata().with_context(reading)?.len();
        if len < self.offset {
            self.offset = 0;
        }
        file.seek(SeekFrom::Start(self.offset))
            .with_context(reading)?;
        let mut file = file.take(len - self.offset);
        let mut bytes = vec![0; 64 * 1024];
        loop {
            let read = file.read(&mut bytes).with_context(reading)?;
            if read == 0 {
                return Ok(());
            }
            take(&bytes[..read], self.offset)?;
            self.offset += read as u64;
        }
    }
}

/// The readable form of one job log, printed as it grows.
struct Conversation {
    adapter: String,
    parse: ChatParseState,
    /// The unfinished last line and its offset.
    pending: Vec<u8>,
    pending_at: u64,
    task: Option<String>,
    revisions: Vec<roomia_core::view::Revision>,
    revisions_shown: usize,
    turns_shown: HashSet<u64>,
    /// The saved turn that only repeats the task was passed over.
    task_repeated: bool,
    /// Agent messages shown, by offset and id: the parser returns one again to mark it final.
    said: HashSet<(u64, Option<String>, String)>,
    /// Commands shown, by id, with their last status.
    commands: HashMap<String, (String, CommandStatus)>,
    /// The text so far of an adapter that prints no JSON.
    plain: String,
}

impl Conversation {
    fn new(adapter: &str, job_id: &str) -> Self {
        Self {
            adapter: adapter.to_owned(),
            parse: ChatParseState::new(job_id),
            pending: Vec::new(),
            pending_at: 0,
            task: None,
            revisions: Vec::new(),
            revisions_shown: 0,
            turns_shown: HashSet::new(),
            task_repeated: false,
            said: HashSet::new(),
            commands: HashMap::new(),
            plain: String::new(),
        }
    }

    fn task(&mut self, task: &str, out: &mut impl Write) -> Result<()> {
        if self.task.is_none() {
            message(out, "Leader", task)?;
            self.task = Some(task.trim().to_owned());
        }
        Ok(())
    }

    fn bytes(&mut self, bytes: &[u8], offset: u64, out: &mut impl Write) -> Result<()> {
        let mut at = offset;
        for part in bytes.split_inclusive(|&byte| byte == b'\n') {
            if self.pending.is_empty() {
                self.pending_at = at;
            }
            at += part.len() as u64;
            self.pending.extend_from_slice(part);
            if part.ends_with(b"\n") {
                self.line(out)?;
            }
        }
        Ok(())
    }

    fn line(&mut self, out: &mut impl Write) -> Result<()> {
        let bytes = std::mem::take(&mut self.pending);
        let text = String::from_utf8_lossy(&bytes);
        self.revisions_before(self.pending_at, out)?;
        // A format the parser does not know is better shown as it is than not at all.
        if detect_family(&self.adapter).is_none() {
            write!(out, "{}", printable(&text))?;
            return Ok(());
        }
        for item in parse_line(&self.adapter, &mut self.parse, &text, self.pending_at) {
            self.item(item, out)?;
        }
        Ok(())
    }

    /// The send-backs that began at or before `offset` of the log.
    fn revisions_before(&mut self, offset: u64, out: &mut impl Write) -> Result<()> {
        while let Some(revision) = self.revisions.get(self.revisions_shown)
            && revision.at_offset.is_some_and(|at| at <= offset)
        {
            message(out, "Leader", &revision.reason)?;
            self.revisions_shown += 1;
        }
        Ok(())
    }

    /// Nothing more is read: with `ended` the last line needs no newline and a command without
    /// an outcome has none to come.
    fn end_of_log(&mut self, ended: bool, out: &mut impl Write) -> Result<()> {
        if !ended {
            return Ok(());
        }
        if !self.pending.is_empty() {
            self.line(out)?;
        }
        for item in finish(&mut self.parse) {
            self.item(item, out)?;
        }
        for revision in self.revisions.iter().skip(self.revisions_shown) {
            message(out, "Leader", &revision.reason)?;
        }
        self.revisions_shown = self.revisions.len();
        Ok(())
    }

    /// The saved turns of the conversation not shown yet; without `replies`, only the prompts.
    fn turns(
        &mut self,
        turns: &[roomia_core::thread::Turn],
        replies: bool,
        out: &mut impl Write,
    ) -> Result<()> {
        for turn in turns {
            let author = match turn.author {
                Author::Person => "You",
                Author::Leader => "Leader",
                Author::Agent => "Agent",
                Author::Roomia | Author::Other(_) => "Roomia",
            };
            if (!replies && turn.author == Author::Agent) || !self.turns_shown.insert(turn.id.0) {
                continue;
            }
            let text = turn.text.trim();
            if !self.task_repeated
                && matches!(turn.author, Author::Person | Author::Leader)
                && self.task.as_deref() == Some(text)
            {
                self.task_repeated = true;
                continue;
            }
            if turn.author == Author::Agent && self.said.iter().any(|(_, _, said)| said == text) {
                continue;
            }
            message(out, author, text)?;
        }
        Ok(())
    }

    fn item(&mut self, item: ChatItem, out: &mut impl Write) -> Result<()> {
        match item.kind {
            ChatKind::LeaderMessage { text } => message(out, "Leader", &text)?,
            ChatKind::AgentMessage { text, .. } => {
                if item.event_id.as_deref() == Some("plain-text") {
                    // Each line of plain output returns the whole text so far.
                    if self.plain.is_empty() {
                        writeln!(out, "\nAgent:")?;
                    }
                    let new = text.strip_prefix(&self.plain).unwrap_or(&text);
                    writeln!(out, "{}", printable(new.trim_start_matches('\n')))?;
                    self.plain = text;
                } else if self
                    .said
                    .insert((item.offset, item.event_id, text.clone()))
                {
                    message(out, "Agent", &text)?;
                }
            }
            ChatKind::Command {
                command,
                status,
                exit_code,
                ..
            } => self.command(item.event_id, &command, status, exit_code, out)?,
            ChatKind::FileChange { path, op, .. } => {
                let verb = match op {
                    FileOp::Add => "added",
                    FileOp::Modify => "edited",
                    FileOp::Delete => "deleted",
                };
                writeln!(out, "{verb} {}", printable(&path))?;
            }
            ChatKind::Thinking | ChatKind::Usage { .. } => {}
        }
        Ok(())
    }

    /// A command is named when first seen, and again only when it did not succeed.
    fn command(
        &mut self,
        id: Option<String>,
        command: &str,
        status: CommandStatus,
        exit_code: Option<i32>,
        out: &mut impl Write,
    ) -> Result<()> {
        use CommandStatus::{Completed, Denied, Failed, Requested, Running, Unknown};
        let mut lines = command.trim().lines();
        let mut first = printable(lines.next().unwrap_or_default());
        if lines.next().is_some() {
            first.push_str(" …");
        }
        let id = id.unwrap_or_default();
        let before = self
            .commands
            .get(&id)
            .filter(|(seen, _)| seen == command)
            .map(|(_, status)| *status);
        let announce = match before {
            None => true,
            Some(Requested | Running) => false,
            // A denial can follow the failed result of the same request.
            Some(Failed) if status == Denied => false,
            // The provider gave the id to the command of a later turn.
            Some(Completed | Failed | Denied | Unknown) => true,
        };
        if announce {
            writeln!(out, "$ {first}")?;
        }
        match status {
            Failed => {
                let code = exit_code.map_or_else(String::new, |code| format!(" (exit {code})"));
                writeln!(out, "  failed{code}: {first}")?;
            }
            Denied => writeln!(out, "  denied: {first}")?,
            Unknown => writeln!(out, "  no outcome: {first}")?,
            Requested | Running | Completed => {}
        }
        self.commands.insert(id, (command.to_owned(), status));
        Ok(())
    }

    /// How the job ended, after the reply file when the log held no message of the agent.
    fn end_of_job(
        &mut self,
        room: &Room,
        job: &roomia_core::view::JobView,
        out: &mut impl Write,
    ) -> Result<()> {
        if self.said.is_empty()
            && self.plain.is_empty()
            && let Ok(reply) =
                fs::read_to_string(roomia_core::view::job_file(room, &job.id, "md")?)
            && !reply.trim().is_empty()
        {
            message(out, "Agent", &reply)?;
        }
        let status = serde_json::to_value(job.status)?;
        let error = job
            .error
            .as_deref()
            .map_or_else(String::new, |error| format!(": {}", clean(error)));
        writeln!(
            out,
            "\n[job {}{error}]",
            status.as_str().unwrap_or_default()
        )?;
        Ok(())
    }
}

/// One message of the conversation, under who wrote it.
fn message(out: &mut impl Write, who: &str, text: &str) -> Result<()> {
    if !text.trim().is_empty() {
        writeln!(out, "\n{who}:\n{}\n", clean(text.trim()))?;
    }
    Ok(())
}

/// Text from a record with its credentials hidden, as the log hides them, safe for a terminal.
fn clean(text: &str) -> String {
    printable(&String::from_utf8_lossy(&redact_secrets(text.as_bytes())))
}

/// Without the control characters that would drive the terminal.
fn printable(text: &str) -> String {
    text.chars()
        .filter(|&c| !c.is_control() || matches!(c, '\n' | '\t'))
        .collect()
}

/// `roomia job cancel --all`: the app's "Cancel jobs and close", for this room only.
pub(crate) fn cancel_all_jobs(id: &str, room_path: &Path) -> Result<()> {
    anyhow::ensure!(id == "cancel", "--all requires job cancel");
    human_command()?;
    let room = Room::open(room_path)?;
    let jobs = Jobs::new(&room);
    let mut found = cancellable_jobs(&room)?;
    if found.is_empty() {
        println!("No running, waiting or queued jobs to cancel.");
        return Ok(());
    }
    // Running jobs go last, so a chair one of them frees cannot start a queued job.
    found.sort_by_key(|(_, status)| *status == JobStatus::Running);
    for (id, _) in &found {
        match jobs.cancel(&format!("id {id}")) {
            Ok(reply) => println!("{reply}"),
            Err(error) => eprintln!("{id}: {error:#}"),
        }
    }
    // A job that ended on its own meanwhile is no failure; one still listed here is.
    let left: Vec<String> = cancellable_jobs(&room)?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    anyhow::ensure!(left.is_empty(), "still not cancelled: {}", left.join(", "));
    Ok(())
}

/// The running, waiting and queued jobs of the room, the ones the app's close dialog cancels.
fn cancellable_jobs(room: &Room) -> Result<Vec<(String, JobStatus)>> {
    Ok(roomia_core::view::job_history(room, Utc::now())?
        .into_iter()
        .filter(|job| {
            matches!(
                job.status,
                JobStatus::Running | JobStatus::Waiting | JobStatus::Queued
            )
        })
        .map(|job| (job.id, job.status))
        .collect())
}

pub(crate) fn check_command(
    dir: Option<PathBuf>,
    base: Option<String>,
    room_path: &Path,
) -> Result<()> {
    let room = Room::open(room_path)?;
    let (text, code) = check_report(roomia_core::check::run_in(
        &room,
        dir.as_deref(),
        base.as_deref(),
    )?);
    // The report words the untrusted notice for an agent; a person reads their own here.
    println!(
        "{}",
        text.replace(&trust::notice(&room), &cli_trust_notice(&room))
    );
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

/// An event line as the CLI shows it. The stored line is written for the leader, whose tool
/// `job_result` the CLI does not have.
fn cli_line(line: &str, job: Option<&str>) -> String {
    match (line.strip_suffix("(read it with job_result)"), job) {
        (Some(rest), Some(id)) => format!("{rest}(read it with `roomia job {id}`)"),
        _ => line.to_owned(),
    }
}

#[test]
fn inbox_names_the_cli_command_instead_of_the_mcp_tool() {
    assert_eq!(
        cli_line("j1 provisional: docs (read it with job_result)", Some("j1")),
        "j1 provisional: docs (read it with `roomia job j1`)"
    );
    assert_eq!(cli_line("j1 done: docs", Some("j1")), "j1 done: docs");
}

pub(crate) fn inbox_command(clear: bool, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    if clear {
        let dropped = roomia_core::events::mark_all_delivered(room.path())?;
        println!("dropped {dropped} events");
    } else {
        let unread = roomia_core::events::unread(room.path());
        println!("{} unread", unread.len());
        for event in unread.iter().take(20) {
            println!(
                "{}  {}  {}",
                event.seq,
                event.kind.name(),
                roomia_core::events::first_line(&cli_line(&event.line, event.job.as_deref()), 160)
            );
        }
        if unread.len() > 20 {
            println!("... {} more", unread.len() - 20);
        }
    }
    Ok(())
}

pub(crate) fn plan_command(action: PlanAction, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    match action {
        PlanAction::Propose {
            goal,
            paths,
            kind,
            max_tasks,
        } => {
            let leader = providers::claude_code::running_leader();
            let proposal = plan::propose(
                &room,
                plan::Request {
                    goal: &goal,
                    paths: &paths,
                    kind,
                    max_tasks,
                    client: leader,
                },
            )?;
            let names = roomia_core::names::Names::load();
            println!("{}", proposal.text(|agent| names.show(agent).to_owned()));
            println!(
                "Prompts: {}. Dispatch: roomia plan dispatch {}",
                roomia_core::plan::Plan::path(room.path(), &proposal.id)?.display(),
                proposal.id
            );
        }
        PlanAction::Dispatch { id, tasks, agents } => {
            can_delegate()?;
            let reply = plan::dispatch(
                &room,
                &id,
                plan::Dispatch {
                    tasks: (!tasks.is_empty()).then_some(tasks),
                    agents: agents.into_iter().collect(),
                    mcp: false,
                    unattended: false,
                    approval_prompt: None,
                },
            )?;
            plan::print_status(&reply);
        }
        PlanAction::Status { id } => {
            let proposal = roomia_core::plan::Plan::load(room.path(), &id)?;
            plan::print_status(&plan::status(&room, &proposal)?);
        }
    }
    Ok(())
}

/// A single wait returns the result directly. A group wait wraps each result with its ID.
fn wait_text(value: &serde_json::Value, room: &Room) -> String {
    let Some(finished) = value["finished"].as_array() else {
        return job_text(value, room);
    };
    let mut lines: Vec<_> = finished
        .iter()
        .map(|job| job_text(&job["result"], room))
        .collect();
    if let Some(pending) = value["pending"].as_array().filter(|ids| !ids.is_empty()) {
        let ids = pending
            .iter()
            .filter_map(serde_json::Value::as_str)
            .collect::<Vec<_>>();
        lines.push(format!("Still waiting for {}", ids.join(", ")));
    }
    lines.join("\n\n")
}

pub(crate) fn untested_note(
    merge: &serde_json::Value,
    room: &Room,
    terminal: bool,
) -> Option<String> {
    if merge["state"] != "accepted_unverified" {
        return None;
    }
    let reason = merge["reason"].as_str().unwrap_or_default();
    if reason.starts_with("no test command") {
        return Some(format!(
            "Nothing was tested: {reason}. Set `command` under [tests] in {}, or run `roomia \
             tests detect --write`.",
            room.path().join("room.toml").display()
        ));
    }
    terminal.then(|| {
        if reason.is_empty() {
            "Changes landed without tests.".to_owned()
        } else {
            format!(
                "Changes landed without tests. {}",
                super::call::terminal_notice(reason)
            )
        }
    })
}

/// `roomia job ID` for a person.
fn job_text(job: &serde_json::Value, room: &Room) -> String {
    let text = |key: &str| job[key].as_str().unwrap_or_default();
    let id = text("id");
    let head: Vec<&str> = ["label", "agent", "model", "status", "phase"]
        .into_iter()
        .map(text)
        .filter(|part| !part.is_empty())
        .collect();
    let mut lines = vec![format!("{} (id {id})", head.join(" · "))];
    let task: String = text("task")
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(100)
        .collect();
    if !task.is_empty() {
        lines.push(format!("task: {task}"));
    }
    if let Some(error) = job["error"].as_str() {
        match error.split_once("Job worktree retained at ") {
            Some((before, kept)) => {
                let cause = ["`.: ", " has landed.: "]
                    .iter()
                    .filter_map(|mark| kept.find(mark).map(|at| at + mark.len()))
                    .min()
                    .map_or("", |at| &kept[at..]);
                let path = kept
                    .split_once(" (nothing to save)")
                    .or_else(|| kept.split_once(" on "))
                    .map_or(kept, |(path, _)| path)
                    .trim_matches('\'');
                let message =
                    super::call::cli_words(&format!("{before}{cause}"), text("agent"), true);
                lines.push(format!("error: {message}"));
                lines.push(if kept.contains(" (nothing to save). Git steps: ") {
                    format!("checkout kept at {path} (nothing to save)")
                } else {
                    format!("checkout kept at {path}; Git steps: roomia job {id} --recover")
                });
            }
            None => lines.push(format!(
                "error: {}",
                super::call::cli_words(error, text("agent"), true)
            )),
        }
    }
    lines.extend(job["message"].as_str().map(str::to_owned));
    if job["status"] == "running"
        && let Some(last) = job["progress"]["text"]
            .as_str()
            .and_then(|progress| progress.lines().last())
    {
        lines.push(format!("latest: {last}"));
    }
    let result = job.get("result").unwrap_or(job);
    let merge = if result["merge"].is_null() {
        &job["merge"]
    } else {
        &result["merge"]
    };
    if let Some(note) = untested_note(merge, room, true) {
        lines.push(note);
    } else if let Some(state) = merge["state"].as_str() {
        let reason = merge["reason"]
            .as_str()
            .map_or_else(String::new, |reason| format!(": {reason}"));
        lines.push(format!("merge: {state}{reason}"));
    }
    if let Some(warning) = result["warning"]
        .as_str()
        .and_then(|text| text.lines().next())
    {
        lines.push(format!("warning: {warning}"));
    }
    if let Some(reply) = result["text"].as_str() {
        lines.push(String::new());
        lines.push(reply.to_owned());
    }
    lines.push(format!("Full record: roomia job {id} --json"));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CONVERSATION_JOB: &str = "chair-job";

    fn save_conversation_job(room: &Room, status: &str) -> Result<PathBuf> {
        let jobs_dir = room.path().join("jobs");
        fs::create_dir_all(&jobs_dir)?;
        let job = json!({
            "id": CONVERSATION_JOB,
            "agent": "codex",
            "task": "read-only conversation",
            "status": status,
            "chair": 1,
            "pid": std::process::id(),
            "started": Utc::now(),
            "session": "session-1",
            "conversation": {"round_trips": 1, "limit": 3, "on_limit": "ask"},
        });
        fs::write(jobs_dir.join("chair-job.json"), serde_json::to_vec(&job)?)?;
        Ok(jobs_dir)
    }

    #[test]
    fn job_reply_keeps_multiline_text_and_reuses_only_explicit_operation_ids() -> Result<()> {
        use roomia_platform::fs::FileLock as _;

        let (_state_dir, _state) = crate::cli::test_support::temp_state();
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs_dir = save_conversation_job(&room, "running")?;
        let runner = fs::File::create(jobs_dir.join("chair-job.run"))?;
        runner.lock_file()?;

        let message = "First line\nSecond line";
        let reply = |operation| {
            reply_to_job(
                &room,
                CONVERSATION_JOB,
                message,
                operation,
                Author::Person,
                false,
            )
        };
        let first = reply(None)?;
        let second = reply(None)?;
        assert_eq!(first["state"], "queued");
        assert_eq!(second["state"], "queued");
        assert_ne!(first["operation"], second["operation"]);
        assert_ne!(first["turn"], second["turn"]);

        let operation = first["operation"]
            .as_str()
            .context("missing operation ID")?;
        assert_eq!(reply(Some(operation.into()))?, first);
        let error = reply(None).unwrap_err();
        assert!(format!("{error:#}").contains("conversation limit of 3 round trips"));
        let thread = Thread::load(room.path(), &ThreadId::new(CONVERSATION_JOB)?)?
            .context("missing conversation thread")?;
        assert_eq!(thread.turns.len(), 2);
        assert!(thread.turns.iter().all(|turn| turn.text == message));
        Ok(())
    }

    #[test]
    fn job_reply_rejection_creates_no_thread() -> Result<()> {
        let (_state_dir, _state) = crate::cli::test_support::temp_state();
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let error = jobs_action_command(
            JobsAction::Reply {
                thread: "missing".into(),
                message: "follow up".into(),
                operation: Some("retry-id".into()),
                author: "person".into(),
                strict: false,
            },
            false,
            room.path(),
        )
        .unwrap_err();
        assert!(format!("{error:#}").contains("no job matches missing"));
        assert!(Thread::load(room.path(), &ThreadId::new("missing")?)?.is_none());
        Ok(())
    }

    #[test]
    fn job_reply_reports_an_error_after_saving_and_identifies_the_retry() -> Result<()> {
        let (_state_dir, _state) = crate::cli::test_support::temp_state();
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs_dir = save_conversation_job(&room, "done")?;
        // Reading the previous reply fails after the new turn has been saved.
        fs::create_dir(jobs_dir.join("chair-job.md"))?;
        let reply = |operation| {
            reply_to_job(
                &room,
                CONVERSATION_JOB,
                "follow up",
                operation,
                Author::Person,
                false,
            )
        };
        let error = reply(None).unwrap_err();
        let thread_id = ThreadId::new(CONVERSATION_JOB)?;
        let thread = Thread::load(room.path(), &thread_id)?.context("missing saved turn")?;
        assert_eq!(thread.turns.len(), 1);
        let operation = thread.turns[0].operation.as_str();
        let reported = format!("{error:#}");
        assert!(
            reported.contains("could not read the last reply"),
            "{reported}"
        );
        assert!(reported.contains(operation), "{reported}");
        assert!(reply(Some(operation.into())).is_err());
        assert_eq!(
            Thread::load(room.path(), &thread_id)?
                .context("missing saved turn")?
                .turns
                .len(),
            1
        );
        Ok(())
    }

    #[test]
    fn wait_shows_replies_pending_jobs_and_why_tests_were_skipped() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let result = json!({"id": "a", "text": "First line\nSecond line",
            "merge": {"state": "accepted_unverified", "reason": "documentation only"}});
        let single = wait_text(&result, &room);
        assert!(single.contains("Changes landed without tests. documentation only"));
        assert!(!single.contains("tests detect"));
        assert!(untested_note(&result["merge"], &room, false).is_none());
        let group = json!({"finished": [{"id": "a", "result": result}], "pending": ["b", "c"]});
        let shown = wait_text(&group, &room);
        assert!(shown.contains("First line\nSecond line"));
        assert!(shown.contains("Still waiting for b, c"));
        Ok(())
    }

    #[test]
    fn job_shows_test_setup_only_for_missing_commands() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let mut job = json!({"id": "a", "result": {"merge": {
            "state": "accepted_unverified", "reason": "no test command configured"
        }}});
        assert!(job_text(&job, &room).contains("roomia tests detect --write"));
        job["result"]["merge"]["state"] = json!("accepted");
        assert!(!job_text(&job, &room).contains("Nothing was tested"));
        Ok(())
    }

    fn log_text(room: &Room, follow: bool, raw: bool) -> Result<String> {
        let mut out = Vec::new();
        print_log(room, CONVERSATION_JOB, follow, raw, &mut out)?;
        Ok(String::from_utf8(out)?)
    }

    #[test]
    fn job_log_reads_as_a_conversation_and_raw_keeps_the_file() -> Result<()> {
        let (_state_dir, _state) = crate::cli::test_support::temp_state();
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs_dir = save_conversation_job(&room, "done")?;
        let command = |kind: &str, code: Option<i32>| {
            json!({"type": kind, "item": {"id": "c1", "type": "command_execution",
                "command": "cargo test", "exit_code": code}})
        };
        let answer = json!({"type": "item.completed",
            "item": {"id": "a1", "type": "agent_message", "text": "All done."}});
        // The last line has no newline: it is read because the job is finished.
        let log = format!(
            "plain stderr\n{}\n{}\n{answer}\n{}",
            command("item.started", None),
            command("item.completed", Some(1)),
            json!({"type": "turn.completed"}),
        );
        fs::write(jobs_dir.join("chair-job.log"), &log)?;

        let shown = log_text(&room, false, false)?;
        assert!(
            shown.contains("Leader:\nread-only conversation"),
            "{shown}"
        );
        assert!(
            shown.contains("$ cargo test\n  failed (exit 1): cargo test"),
            "{shown}"
        );
        assert_eq!(shown.matches("$ cargo test").count(), 1, "{shown}");
        assert_eq!(shown.matches("All done.").count(), 1, "{shown}");
        assert!(shown.contains("[job done]"), "{shown}");
        assert!(!shown.contains("item.completed"), "{shown}");
        assert_eq!(log_text(&room, false, true)?, log);
        assert_eq!(log_text(&room, true, true)?, log);
        Ok(())
    }

    #[test]
    fn job_log_hides_credentials_of_record_text_and_needs_a_log() -> Result<()> {
        let (_state_dir, _state) = crate::cli::test_support::temp_state();
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs_dir = save_conversation_job(&room, "done")?;
        assert!(log_text(&room, false, false).is_err());
        assert!(log_text(&room, true, false).is_err());
        fs::write(jobs_dir.join("chair-job.log"), "")?;
        // The reply file stands in for a log without a message of the agent.
        fs::write(
            jobs_dir.join("chair-job.md"),
            "key sk-abcdefghijklmnopqrstuv\u{1b}[2J",
        )?;
        let shown = log_text(&room, false, false)?;
        assert!(shown.contains("Agent:\nkey sk-[redacted]"), "{shown}");
        assert!(!shown.contains('\u{1b}'), "{shown}");
        Ok(())
    }

    #[test]
    fn job_log_follow_prints_what_is_appended_until_the_job_ends() -> Result<()> {
        use roomia_platform::fs::FileLock as _;

        /// Appends to the log and ends the job once the first pass is flushed.
        struct Ending {
            shown: Vec<u8>,
            jobs_dir: PathBuf,
            /// What is still to be appended to the log.
            rest: String,
            ended: bool,
        }
        impl Write for Ending {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.shown.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                if !std::mem::replace(&mut self.ended, true) {
                    let mut log = fs::OpenOptions::new()
                        .append(true)
                        .open(self.jobs_dir.join("chair-job.log"))?;
                    log.write_all(self.rest.as_bytes())?;
                    let record = self.jobs_dir.join("chair-job.json");
                    let running = fs::read_to_string(&record)?;
                    fs::write(&record, running.replace("\"running\"", "\"done\""))?;
                }
                Ok(())
            }
        }

        let (_state_dir, _state) = crate::cli::test_support::temp_state();
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs_dir = save_conversation_job(&room, "running")?;
        let runner = fs::File::create(jobs_dir.join("chair-job.run"))?;
        runner.lock_file()?;
        let line = |text: &str| {
            json!({"type": "item.completed", "item": {"type": "agent_message", "text": text}})
                .to_string()
        };
        let second = line("second");
        let cut = second.find("ond").context("cut")?;
        fs::write(
            jobs_dir.join("chair-job.log"),
            format!("{}\n{}", line("first"), &second[..cut]),
        )?;

        let mut out = Ending {
            shown: Vec::new(),
            jobs_dir,
            rest: format!("{}\n", &second[cut..]),
            ended: false,
        };
        print_log(&room, CONVERSATION_JOB, true, false, &mut out)?;
        let shown = String::from_utf8(out.shown)?;
        assert_eq!(shown.matches("Agent:\nfirst").count(), 1, "{shown}");
        assert_eq!(shown.matches("Agent:\nsecond").count(), 1, "{shown}");
        assert!(shown.contains("[job done]"), "{shown}");
        Ok(())
    }

    /// #394: a kept checkout with nothing to save offers no recovery steps.
    #[test]
    fn job_text_offers_git_steps_only_when_there_is_work_to_recover() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let text = |kept: &str| {
            let error = format!("Job worktree retained at {kept}.: agent failed");
            job_text(&serde_json::json!({"id": "a", "error": error}), &room)
        };

        let nothing = text("/w (nothing to save). Git steps: `roomia job a --recover`");
        assert!(
            nothing.contains("checkout kept at /w (nothing to save)"),
            "{nothing}"
        );
        assert!(!nothing.contains("--recover"), "{nothing}");

        let spaced = text("'/my work' (nothing to save). Git steps: `roomia job a --recover`");
        assert!(spaced.contains("checkout kept at /my work (nothing to save)"));
        let saved = text("/w on roomia/a.\nInspect it with `git -C /w status`");
        assert!(saved.contains("roomia job a --recover"), "{saved}");
        Ok(())
    }
}
