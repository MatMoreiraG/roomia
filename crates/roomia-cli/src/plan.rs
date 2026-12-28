//! `roomia plan` and MCP `plan` / `plan_dispatch`: propose a split of a goal over files and
//! folders (`roomia_core::plan`), then dispatch the approved tasks as background jobs in their
//! own checkouts, which land through the merge queue.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Result, ensure};
use chrono::Utc;
use roomia_core::{
    access::{JobAccess, MAX_ENTRIES},
    call_policy::RoomPolicy,
    events,
    jobs::{Jobs, statusline_jobs},
    names::Names,
    plan::{self, Inputs, MAX_TASKS, Plan, Ranked, State, TaskRef},
    room::Room,
    route::{Candidate, Settings, Tier},
};
use serde_json::{Value, json};

use crate::{briefing, calls};

/// What the leader asks for.
pub struct Request<'a> {
    pub goal: &'a str,
    pub paths: &'a [String],
    pub tier: Option<Tier>,
    pub kind: Option<String>,
    /// Defaults to the room's chairs.
    pub max_tasks: Option<usize>,
    /// The leader's client (MCP `clientInfo.name`), to find its own account.
    pub client: Option<&'a str>,
}

/// What is wrong with a ranked agent's quota, if anything: no points left in the short window,
/// or its weekly share used up.
fn quota_note(candidate: &Candidate) -> Option<String> {
    if candidate
        .five_hour
        .as_ref()
        .is_some_and(|window| window.points_left <= 0.0)
    {
        return Some("5-hour window full".into());
    }
    candidate
        .headroom_per_day
        .is_some_and(|daily| daily <= 0.0)
        .then(|| "weekly share used up".into())
}

/// True when the agent's role ceiling is intern: its calls cannot edit the workspace or run a shell.
fn intern_only(
    settings: &Settings,
    policy: Option<&roomia_core::roles::Policy>,
    agent: &str,
) -> bool {
    policy
        .and_then(|policy| settings.agent_roles(agent, policy).ok())
        .is_some_and(|roles| roles.max_role == "intern")
}

/// Build and save a plan. Routing runs once on the goal: quota, cost and fit are the same for
/// every part, and the parts are then spread over the ranking.
pub fn propose(room: &Room, request: Request) -> Result<Plan> {
    let settings = Settings::load(room.path())?;
    let policy = roomia_core::roles::Policy::load(room).ok();
    let names = Names::load();
    let (ranked, skipped, route_error) = match crate::route_task(
        room,
        request.goal,
        request.tier,
        request.kind.as_deref(),
        &settings,
    ) {
        Ok(decision) => (
            decision
                .ranked
                .into_iter()
                .filter(|candidate| candidate.reserved.is_none())
                .map(|candidate| Ranked {
                    chairs: settings.chairs(&candidate.agent),
                    quota_note: quota_note(&candidate),
                    intern_only: intern_only(&settings, policy.as_ref(), &candidate.agent),
                    agent: candidate.agent,
                    model: candidate.model,
                })
                .collect(),
            decision
                .skipped
                .into_iter()
                .map(|(agent, why)| (names.show(&agent).to_owned(), why))
                .collect(),
            None,
        ),
        Err(error) => (Vec::new(), Vec::new(), Some(format!("{error:#}"))),
    };
    let (avoid, costs) = match briefing::estimate_inputs(room, request.client) {
        Ok((setup, costs)) => (
            setup
                .leader()
                .map(|leader| leader.agents.clone())
                .unwrap_or_default(),
            costs,
        ),
        Err(_) => (Vec::new(), room.cost_history().unwrap_or_default()),
    };
    let max_tasks = match request.max_tasks {
        Some(max) => max,
        None => RoomPolicy::load(room.path())
            .map_or(4, |policy| policy.chairs)
            .clamp(1, MAX_TASKS),
    };
    let history = statusline_jobs(room.path());
    let plan = plan::propose(Inputs {
        goal: request.goal,
        paths: request.paths,
        workspace: &room.workspace(),
        max_tasks,
        tier: request.tier.map(|tier| tier.name().to_owned()),
        kind: request.kind,
        ranked,
        route_error,
        avoid,
        skipped,
        history: &history,
        costs: &costs,
        now: Utc::now(),
    })?;
    plan.save(room.path())?;
    Ok(plan)
}

/// The plan as JSON for MCP: the text the leader reads, the file with the full prompts, and
/// each task without its prompt.
pub fn proposal_json(room: &Room, plan: &Plan) -> Result<Value> {
    let names = Names::load();
    let tasks: Vec<Value> = plan
        .tasks
        .iter()
        .map(|task| {
            json!({
                "n": task.n, "paths": task.paths, "stage": task.stage, "after": task.after,
                "agent": task.agent.as_deref().map(|agent| names.show(agent)),
                "model": task.model, "reason": task.reason, "estimate": task.estimate,
                "read_only": task.read_only,
            })
        })
        .collect();
    Ok(json!({
        "id": plan.id,
        "text": plan.text(|agent| names.show(agent).to_owned()),
        "file": Plan::path(room.path(), &plan.id)?,
        "tasks": tasks,
        "warnings": plan.warnings,
    }))
}

fn job_state(jobs: &Jobs, id: &str) -> State {
    match jobs.status(Some(&format!("id {id}"))) {
        Ok(status) => State::of_job(
            status["status"].as_str().unwrap_or("unknown"),
            status["merge"]["state"].as_str(),
            status["error"].as_str(),
        ),
        Err(error) => State::NotLanded(format!("job {id} unreadable: {error:#}")),
    }
}

/// Where every task of the plan stands, with one summary line.
pub fn status(room: &Room, plan: &Plan) -> Result<Value> {
    let jobs = Jobs::new(room);
    let names = Names::load();
    let states = plan::states(plan, |id| job_state(&jobs, id));
    let tasks: Vec<Value> = plan
        .tasks
        .iter()
        .zip(&states)
        .map(|(task, state)| {
            let agent = task.dispatched_agent.as_ref().or(task.agent.as_ref());
            let mut value = json!({
                "n": task.n, "paths": task.paths, "stage": task.stage,
                "agent": agent.map(|agent| names.show(agent)),
                "state": state.label(),
            });
            if let Some(job) = &task.job {
                value["job"] = job.clone().into();
            }
            if let Some(error) = task.error.as_ref().filter(|_| task.job.is_none()) {
                value["dispatch_error"] = error.clone().into();
            }
            value
        })
        .collect();
    Ok(json!({
        "id": plan.id,
        "summary": plan::summary(plan, &states),
        "tasks": tasks,
    }))
}

/// Which tasks to dispatch and on which agents.
#[derive(Default)]
pub struct Dispatch<'a> {
    pub approval_prompt: Option<&'a calls::ApprovalPrompt<'a>>,
    /// Task numbers; `None` means every task that is ready.
    pub tasks: Option<Vec<usize>>,
    /// Task number to agent, replacing the proposal.
    pub agents: BTreeMap<usize, String>,
    pub mcp: bool,
    /// No leader waits on this dispatch (a task that started itself): a task at an ask level is
    /// refused instead of asking in the app.
    pub unattended: bool,
}

/// Start every selected task that is ready: not started yet and with each earlier overlapping
/// task landed. Each starts as an ordinary background call in its own checkout; one refused
/// call is reported and the others still start. Run again after earlier tasks land to start
/// the ones waiting on them; tasks already started are left alone.
pub fn dispatch(room: &Room, id: &str, request: Dispatch<'_>) -> Result<Value> {
    let plan = Plan::load(room.path(), id)?;
    let count = plan.tasks.len();
    let selected: Option<BTreeSet<usize>> = request.tasks.map(|tasks| tasks.into_iter().collect());
    for n in selected.iter().flatten().chain(request.agents.keys()) {
        ensure!(
            (1..=count).contains(n),
            "plan {id} has tasks 1 to {count}, not {n}"
        );
    }
    let jobs = Jobs::new(room);
    let states = plan::states(&plan, |job| job_state(&jobs, job));
    let tier = plan.tier.as_deref().map(str::parse::<Tier>).transpose()?;
    let mut started = Vec::new();
    let mut refused = Vec::new();
    let mut dispatch_errors = Vec::new();
    for (task, state) in plan.tasks.iter().zip(&states) {
        if *state != State::Proposed || selected.as_ref().is_some_and(|set| !set.contains(&task.n))
        {
            continue;
        }
        let agent = request
            .agents
            .get(&task.n)
            .or(task.agent.as_ref())
            .map_or("auto", String::as_str)
            .to_owned();
        let read_only = task.read_only || plan.kind.as_deref() == Some("review");
        let result = task_access(room, &task.paths, read_only).and_then(|access| {
            calls::call(
                room,
                &agent,
                &task.prompt,
                calls::Options {
                    approval_prompt: request.approval_prompt,
                    access,
                    background: Some(true),
                    worktree: Some(true),
                    tier,
                    kind: plan.kind.clone(),
                    plan: Some(calls::PlanMembership::Task(TaskRef {
                        id: plan.id.clone(),
                        task: task.n,
                    })),
                    mcp: request.mcp,
                    // The leader waits on a dispatch it asked for; a task at an ask level asks
                    // in the app.
                    interactive: !request.unattended,
                    ..Default::default()
                },
            )
        });
        match result {
            Ok(result) => {
                let mut line = json!({"n": task.n, "job": result["id"], "agent": result["agent"], "chair": result["chair"]});
                if let Some(warning) = result["warning"].as_str() {
                    line["warning"] = warning.into();
                }
                started.push(line);
            }
            Err(error) => {
                // `calls::call` rechecks the quota at dispatch; a limit hands the task back.
                let error = dispatch_error(&agent, &error);
                dispatch_errors.push((task.n, error.clone()));
                refused.push(json!({"n": task.n, "agent": agent, "error": error}));
            }
        }
    }
    let plan = if refused.is_empty() {
        Plan::load(room.path(), id)?
    } else {
        let _lock = Plan::lock(room.path())?;
        let mut plan = Plan::load(room.path(), id)?;
        let mut changed = false;
        for (n, error) in &dispatch_errors {
            if let Some(task) = plan
                .tasks
                .iter_mut()
                .find(|task| task.n == *n && task.job.is_none())
            {
                task.error = Some(error.clone());
                changed = true;
            }
        }
        if changed {
            plan.save(room.path())?;
        }
        plan
    };
    let mut reply = status(room, &plan)?;
    reply["started"] = started.into();
    if !refused.is_empty() {
        reply["refused"] = refused.into();
        reply["hint"] = "Refused tasks stay ready: fix the cause and dispatch again, name another \
            agent for them, or link a direct call to the plan task."
            .into();
    }
    Ok(reply)
}

/// A plan task declares its own paths (#227): reads for a read-only task, else edits.
fn task_access(room: &Room, paths: &[String], read_only: bool) -> Result<Option<JobAccess>> {
    let workspace = room.workspace();
    let paths = if paths.len() > MAX_ENTRIES {
        vec![".".to_owned()]
    } else {
        paths
            .iter()
            .map(|path| {
                if path != "." && workspace.join(path).is_dir() {
                    format!("{}/", path.trim_end_matches('/'))
                } else {
                    path.clone()
                }
            })
            .collect()
    };
    let (edit, read) = if read_only {
        (Vec::new(), paths)
    } else {
        (paths, Vec::new())
    };
    JobAccess::declare(workspace.as_path(), edit, Vec::new(), read)
}

fn dispatch_error(agent: &str, error: &anyhow::Error) -> String {
    let detail: String = format!("{error:#}").chars().take(600).collect();
    if roomia_core::adapter::provider_refusal(error).is_some() {
        format!("{agent} is limited: {detail}")
    } else {
        detail
    }
}

#[test]
fn dispatch_names_provider_limits_without_claiming_the_call_never_started() {
    let error =
        anyhow::Error::new(roomia_core::adapters::cursor::QuotaRefused).context("work saved");
    assert!(dispatch_error("cursor", &error).starts_with("cursor is limited: work saved"));
    assert_eq!(
        dispatch_error("cursor", &anyhow::anyhow!("bad model")),
        "bad model"
    );
}

/// `roomia plan dispatch` and `status` print the summary, then one line per task.
pub fn print_status(reply: &Value) {
    if let Some(summary) = reply["summary"].as_str() {
        println!("{summary}");
    }
    for task in reply["tasks"].as_array().into_iter().flatten() {
        let paths: Vec<&str> = task["paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        println!(
            "{}. {} -> {} {}{}",
            task["n"],
            paths.join(", "),
            task["agent"].as_str().unwrap_or("auto"),
            task["state"].as_str().unwrap_or_default(),
            task["job"]
                .as_str()
                .map_or(String::new(), |job| format!(" (job {job})")),
        );
    }
    for refused in reply["refused"].as_array().into_iter().flatten() {
        eprintln!(
            "Task {} not started on {}: {}",
            refused["n"],
            refused["agent"].as_str().unwrap_or("auto"),
            refused["error"].as_str().unwrap_or_default()
        );
    }
    for started in reply["started"].as_array().into_iter().flatten() {
        if let Some(warning) = started["warning"].as_str() {
            eprintln!("Task {}: {warning}", started["n"]);
        }
    }
    if let Some(hint) = reply["hint"].as_str() {
        eprintln!("{hint}");
    }
}

/// Called once the job `job` has finished. When it was a task of a saved plan and it landed, start
/// the tasks ordered right after it that are now ready, as `dispatch` would, and tell the leader
/// once when the last task has landed. Safe to call again for the same job, after a restart too:
/// a task with a job is never started, a refused task stays ready and is tried again only when a task before it lands, and a
/// notice is logged once per key. Nothing here fails the job that called it.
pub fn advance(room: &Room, job: &str) {
    if let Err(error) = advance_inner(room, job) {
        eprintln!("roomia: plan follow-up for job {job}: {error:#}");
    }
}

fn advance_inner(room: &Room, job: &str) -> Result<()> {
    // A called agent may not delegate, and a task start is a delegation.
    if std::env::var_os("ROOMIA_ROLE").is_some()
        && std::env::var("ROOMIA_DELEGATE").as_deref() != Ok("1")
    {
        return Ok(());
    }
    let Some(plan) = Plan::holding(room.path(), job) else {
        return Ok(());
    };
    let Some(landed) = plan
        .tasks
        .iter()
        .find(|task| task.job.as_deref() == Some(job))
        .map(|task| task.n)
    else {
        return Ok(());
    };
    let jobs = Jobs::new(room);
    let states = plan::states(&plan, |id| job_state(&jobs, id));
    if states[landed - 1] != State::Landed {
        return Ok(());
    }
    let ready = plan::ready_after(&plan, &states, landed);
    if !ready.is_empty() {
        let reply = dispatch(
            room,
            &plan.id,
            Dispatch {
                tasks: Some(ready),
                // The leader's unread-results rule applies, as it does to `plan_dispatch`.
                mcp: true,
                unattended: true,
                ..Default::default()
            },
        )?;
        let notices: Vec<_> = reply["refused"]
            .as_array()
            .into_iter()
            .flatten()
            // Another runner started the task first: nothing to report.
            .filter(|refused| {
                !refused["error"]
                    .as_str()
                    .is_some_and(|e| e.contains("already has job"))
            })
            .map(|refused| {
                let n = &refused["n"];
                let why = events::first_line(refused["error"].as_str().unwrap_or_default(), 200);
                events::plan_notice(
                    format!("plan:{}:task:{n}:not-started", plan.id),
                    format!(
                        "Plan {}: task {n} did not start after task {landed} landed ({why}). \
                         It stays ready: fix the cause and run plan_dispatch again.",
                        plan.id
                    ),
                )
            })
            .collect();
        events::append(room.path(), notices)?;
    }
    let plan = Plan::load(room.path(), &plan.id)?;
    let states = plan::states(&plan, |id| job_state(&jobs, id));
    if states.iter().all(|state| *state == State::Landed) {
        events::append(
            room.path(),
            [events::plan_notice(
                format!("plan:{}:landed", plan.id),
                plan::summary(&plan, &states),
            )],
        )?;
    }
    Ok(())
}
