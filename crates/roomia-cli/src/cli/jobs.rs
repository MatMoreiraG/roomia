use std::{
    fs,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use chrono::Utc;
use roomia_core::{
    jobs::{Dismissal, Jobs, Status as JobStatus},
    room::Room,
    thread::{Author, DeliveryState, NewTurn, OperationId, Thread, ThreadId, TurnId},
};

use super::{
    args::{JobsAction, PlanAction, WaitUntil},
    common::{can_delegate, human_command},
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

pub(crate) fn cost_command(since: Option<Duration>, by: cost::By, room_path: &Path) -> Result<()> {
    print!("{}", cost::table(&Room::open(room_path)?, since, by)?);
    Ok(())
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

/// Handle `roomia jobs <action>` subcommands.
pub(crate) fn jobs_action_command(
    action: JobsAction,
    room_path: &Path,
) -> Result<()> {
    let room = Room::open(room_path)?;
    let jobs = Jobs::new(&room);
    match action {
        JobsAction::Reply {
            thread,
            message,
            operation,
            author,
            strict,
        } => {
            let op = operation
                .map(OperationId::new)
                .transpose()?
                .unwrap_or_else(|| OperationId::new(&message).unwrap());
            let author_enum = parse_author(&author)?;
            // Try to use Jobs::send_conversation_turn for conversation threads (jobs with a conversation).
            // This will enqueue the turn and launch it immediately if the chair is free.
            // If the job doesn't have a conversation, fall back to Thread::append.
            let result = jobs.send_conversation_turn(
                &room,
                &thread,
                op.clone(),
                author_enum.clone(),
                &message,
                strict,
            );
            let receipt = match result {
                Ok(value) => value,
                Err(_) => {
                    // Fall back to direct thread append for non-conversation threads.
                    let thread_id = ThreadId::new(thread.clone())?;
                    let new_turn = NewTurn {
                        operation: op,
                        author: author_enum,
                        text: message,
                        state: DeliveryState::Queued,
                        strict,
                        job: Some(thread.clone()),
                    };
                    let appended = Thread::append(room.path(), &thread_id, new_turn, Utc::now())?;
                    let turn = appended.turn();
                    serde_json::json!({
                        "thread": thread_id.as_str(),
                        "turn": turn.id.0,
                        "operation": turn.operation.as_str(),
                        "state": turn.state,
                        "started": false,
                    })
                }
            };
            println!("{}", serde_json::to_string(&receipt)?);
        }
        JobsAction::Status { thread, json } => {
            let thread_id = ThreadId::new(thread.clone())?;
            let thread_opt = Thread::load(room.path(), &thread_id)?;
            if json {
                let value = thread_opt.map_or(serde_json::json!({"thread": thread, "turns": []}), |t| {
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
                    println!("Thread: {} (created: {})", thread.id, thread.created.to_rfc3339());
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
            let thread_id = ThreadId::new(thread.clone())?;
            let turn_id = TurnId(turn);
            // Use Jobs::cancel_turn which handles both queued and running turns for conversation threads.
            let result = jobs.cancel_turn(&thread, turn_id)?;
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
    (recover, json): (bool, bool),
    room_path: &Path,
) -> Result<()> {
    let room = Room::open(room_path)?;
    let jobs = Jobs::new(&room);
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
            let path = jobs.log_file(selector)?;
            let mut log =
                fs::File::open(&path).with_context(|| format!("reading {}", path.display()))?;
            io::copy(&mut log, &mut io::stdout().lock())?;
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
            if more.is_empty() {
                // One id keeps the plain result output.
                println!("{}", jobs.wait(first, timeout)?);
            } else {
                let ids: Vec<&str> = std::iter::once(first)
                    .chain(more.iter().map(String::as_str))
                    .collect();
                let all = until == Some(WaitUntil::All);
                println!("{}", jobs.wait_many(&ids, all, timeout)?);
            }
        }
        _ => {
            anyhow::ensure!(target.is_none(), "unexpected second job id");
            let mut status = jobs.status(Some(&id))?;
            if status["status"] == "done" {
                let id = status["id"].as_str().context("missing job id")?;
                status["result"] = jobs.result(&format!("id {id}"))?;
            }
            if json || !io::stdout().is_terminal() {
                println!("{status}");
            } else {
                println!("{}", job_text(&status, &room));
            }
        }
    }
    Ok(())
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
    println!("{text}");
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
            tier,
            kind,
            max_tasks,
        } => {
            let leader = providers::claude_code::running_leader();
            let proposal = plan::propose(
                &room,
                plan::Request {
                    goal: &goal,
                    paths: &paths,
                    tier,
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

/// What to say when work landed and no test command was there to check it.
pub(crate) fn untested_note(merge: &serde_json::Value, room: &Room) -> Option<String> {
    let reason = merge["reason"]
        .as_str()
        .filter(|reason| reason.starts_with("no test command"))?;
    (merge["state"] == "accepted_unverified").then(|| {
        format!(
            "Nothing was tested: {reason}. Set `command` under [tests] in {}, or run `roomia \
             tests detect --write`.",
            room.path().join("room.toml").display()
        )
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
    lines.push(format!("task: {task}"));
    if let Some(error) = job["error"].as_str() {
        match error.split_once("Job worktree retained at ") {
            Some((before, kept)) => {
                let cause = ["`.: ", " has landed.: "]
                    .iter()
                    .filter_map(|mark| kept.find(mark).map(|at| at + mark.len()))
                    .min()
                    .map_or("", |at| &kept[at..]);
                let path = kept
                    .split([' ', '\n'])
                    .next()
                    .unwrap_or_default()
                    .trim_matches('\'');
                lines.push(format!("error: {before}{cause}"));
                lines.push(if kept.contains(" (nothing to save). Git steps: ") {
                    format!("checkout kept at {path} (nothing to save)")
                } else {
                    format!("checkout kept at {path}; Git steps: roomia job {id} --recover")
                });
            }
            None => lines.push(format!("error: {error}")),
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
    let result = &job["result"];
    let merge = if result["merge"].is_null() {
        &job["merge"]
    } else {
        &result["merge"]
    };
    if let Some(state) = merge["state"].as_str() {
        let reason = merge["reason"]
            .as_str()
            .map_or_else(String::new, |reason| format!(": {reason}"));
        lines.push(format!("merge: {state}{reason}"));
    }
    lines.extend(untested_note(merge, room));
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
    use roomia_core::{
        adapter::Config,
        jobs::{Job, Status},
        route::ConversationOnLimit,
        thread::{Author, DeliveryState, NewTurn, OperationId, Thread, ThreadId},
    };
    use std::process;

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

        let saved = text("/w on roomia/a.\nInspect it with `git -C /w status`");
        assert!(saved.contains("roomia job a --recover"), "{saved}");
        Ok(())
    }

    #[test]
    fn jobs_action_reply_creates_thread_and_returns_receipt() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        
        // Create a job to have a thread
        let mut job = Job::queued("test-job".into(), "claude", &Config::default(), "task", process::id());
        jobs.save(&job)?;
        
        // Reply to the thread
        let output = jobs_action_command(
            JobsAction::Reply {
                thread: "test-job".into(),
                message: "Hello, thread!".into(),
                operation: None,
                author: "person".into(),
                strict: false,
            },
            room.path(),
        );
        
        // Should succeed and return a receipt
        assert!(output.is_ok());
        
        // Verify the thread was created with the turn
        let thread = Thread::load(room.path(), &ThreadId::new("test-job")?)?.context("thread not found")?;
        assert_eq!(thread.turns.len(), 1);
        assert_eq!(thread.turns[0].text, "Hello, thread!");
        assert_eq!(thread.turns[0].state, DeliveryState::Queued);
        Ok(())
    }

    #[test]
    fn jobs_action_status_shows_thread() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        
        // Create a job and add a turn to its thread
        let mut job = Job::queued("test-job2".into(), "claude", &Config::default(), "task", process::id());
        jobs.save(&job)?;
        
        let new_turn = NewTurn {
            operation: OperationId::new("op1")?,
            author: Author::Person,
            text: "First turn".into(),
            state: DeliveryState::Queued,
            strict: false,
            job: Some("test-job2".into()),
        };
        Thread::append(room.path(), &ThreadId::new("test-job2")?, new_turn, Utc::now())?;
        
        // Status should show the thread
        let output = jobs_action_command(
            JobsAction::Status {
                thread: "test-job2".into(),
                json: false,
            },
            room.path(),
        );
        
        assert!(output.is_ok());
        
        // JSON output should work too
        let output = jobs_action_command(
            JobsAction::Status {
                thread: "test-job2".into(),
                json: true,
            },
            room.path(),
        );
        
        assert!(output.is_ok());
        Ok(())
    }

    #[test]
    fn jobs_action_cancel_cancels_queued_turn() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let room = Room::init(temp.path())?;
        let jobs = Jobs::new(&room);
        
        // Create a finished read-only job with a conversation
        let mut job = Job::running("test-job3".into(), "claude", &Config::default(), "task", process::id());
        job.status = Status::Done;
        job.chair = Some(1);
        job.session = Some("session-1".into());
        job.finished = Some(Utc::now());
        jobs.save(&job)?;
        jobs.hold_conversation("test-job3", 3, ConversationOnLimit::Cancel)?;
        
        // Add a queued turn
        let new_turn = NewTurn {
            operation: OperationId::new("op1")?,
            author: Author::Person,
            text: "Turn to cancel".into(),
            state: DeliveryState::Queued,
            strict: false,
            job: Some("test-job3".into()),
        };
        let appended = Thread::append(room.path(), &ThreadId::new("test-job3")?, new_turn, Utc::now())?;
        let turn_id = appended.turn().id;
        
        // Cancel the turn
        let output = jobs_action_command(
            JobsAction::Cancel {
                thread: "test-job3".into(),
                turn: turn_id.0,
            },
            room.path(),
        );
        
        assert!(output.is_ok());
        
        // Verify the turn was cancelled
        let thread = Thread::load(room.path(), &ThreadId::new("test-job3")?)?.context("thread not found")?;
        let cancelled_turn = thread.turns.iter().find(|t| t.id == turn_id).context("turn not found")?;
        assert_eq!(cancelled_turn.state, DeliveryState::Cancelled);
        Ok(())
    }
}
