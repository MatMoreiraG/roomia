use super::*;

/// Start the job, in the background or waiting for it, and attach the warnings to the reply.
#[allow(clippy::too_many_arguments)]
pub(super) fn start_job(
    cx: &CallContext,
    attempts: Vec<Attempt>,
    first_name: &str,
    options: Options<'_>,
    shell: ShellNote,
    above_reasons: BTreeMap<String, String>,
    background: bool,
    warnings: Vec<String>,
    displayed_warnings: &[String],
    edit: Option<(&str, &str)>,
) -> Result<Value> {
    let CallContext {
        room,
        task,
        ref policy,
        ref jobs,
        detached,
        strict,
        auto,
        ..
    } = *cx;
    let first = attempts.first().context("no agent to call")?;
    let inherited = kept_note(&options, first);
    let model_reason = written_reason(&options);
    let warning = warnings
        .iter()
        .filter(|warning| !displayed_warnings.contains(warning))
        .cloned()
        .collect::<Vec<_>>()
        .join(" ");
    let (plan_task, outside_plan_reason) = match options.plan {
        Some(PlanMembership::Task(link)) => (Some(link), None),
        Some(PlanMembership::Outside(reason)) => (None, Some(reason)),
        None => (None, None),
    };
    // A leader waits on an interactive call (MCP, `roomia call`, plan dispatch): through the door
    // they all meet the unread lock. The worker and the gardener are unattended and skip it.
    let leader_lock = options.mcp || (detached && options.interactive);
    let shown = warnings.clone();
    // The list (or the shell_free reason) is kept only for a call that runs senior; an intern
    // or junior call ignores it.
    let senior = first.config.role.as_deref() == Some(Role::Operator.name());
    // The conversation the job opens when this first turn finishes `done` (#249); the limit
    // and the on-limit behaviour come from the agent's routing table.
    let conversation = options
        .conversation
        .then(|| {
            let name = first.instance_name();
            anyhow::ensure!(
                cx.settings.conversation(name),
                "{name} does not allow conversations; set conversation = true in its routing table"
            );
            Ok::<_, anyhow::Error>(Conversation {
                round_trips: 1,
                limit: cx.settings.conversation_round_trips(name),
                on_limit: cx.settings.conversation_on_limit(name),
            })
        })
        .transpose()?;
    let submission = Submission {
        brief: options.brief,
        plan_task,
        outside_plan_reason,
        model_reason,
        above_default_reasons: above_reasons,
        warnings,
        paths: options.paths,
        access: options.access.clone(),
        max_unread: leader_lock.then_some(policy.leader.max_unread),
        decision: options.decision,
        shell: roomia_core::expected_shell::ShellDeclaration {
            expected_shell: if senior {
                options.expected_shell
            } else {
                Vec::new()
            },
            shell_free: options.shell_free.filter(|_| senior),
            role_downgraded: shell.role_downgraded.clone(),
            shell_undeclared: shell.shell_undeclared.clone(),
        },
        conversation,
        // A called agent that delegates blocks itself, not the leader.
        leader_waits: options.interactive
            && !background
            && std::env::var_os("ROOMIA_ROLE").is_none(),
        meeting_guest: options.meeting_guest,
    };
    let result = if background || detached || edit.is_some() {
        // A sync call through the door is submit + wait: the job outlives a caller that dies
        // and stays unread until the wait delivers it.
        submit(
            room,
            jobs,
            &attempts,
            task,
            options.mcp,
            strict,
            auto,
            submission,
            edit,
        )
        .and_then(|started| {
            if background {
                Ok(started)
            } else {
                wait_submitted(jobs, &started, &shown)
            }
        })
    } else {
        jobs.run_sync_with(
            first.agent.name(),
            &first.config.clone(),
            task,
            |id| execute(room, task, attempts, options.mcp, auto, false, id),
            Value::clone,
            submission,
        )
    };
    let mut result = result;
    if let Ok(value) = result.as_mut() {
        if let Some(access) = &options.access {
            value["access"] = json!(access);
        }
        shell.add_to(value);
        if let Some(note) = inherited {
            value["inherited"] = note.into();
        }
    }
    if background
        && let Ok(value) = result.as_mut()
        && let Some(note) = busy_agent_note(room, jobs, first_name, value)
    {
        append_warning(value, note);
    }
    if warning.is_empty() {
        return result;
    }
    match result {
        Ok(mut result) => {
            append_warning(&mut result, warning);
            Ok(result)
        }
        Err(error) => {
            if !options.mcp {
                eprintln!("Warning: {warning}");
            }
            Err(error)
        }
    }
}

/// The one door every detached call starts through (comms revamp C11): one job record under the
/// jobs lock, the unread lock in `submission`, and a detached `job-run` runner that executes the
/// attempts. `strict` makes the runner recheck quota as MCP does (`check_quota`).
#[allow(clippy::too_many_arguments)]
fn submit(
    room: &Room,
    jobs: &Jobs,
    attempts: &[Attempt],
    task: &str,
    mcp: bool,
    strict: bool,
    auto: bool,
    submission: Submission,
    edit: Option<(&str, &str)>,
) -> Result<Value> {
    let first = attempts.first().context("no agent to call")?;
    let plan = json!({
        "attempts": attempts.iter().map(Attempt::to_json).collect::<Vec<_>>(),
        "mcp": mcp,
        "strict": strict,
        "auto": auto,
    });
    if let Some((meeting, request)) = edit {
        return jobs.start_meeting_edit(
            room,
            meeting,
            request,
            first.agent.name(),
            &first.config,
            plan,
            submission,
        );
    }
    jobs.start_with(
        room,
        first.agent.name(),
        &first.config,
        task,
        plan,
        submission,
    )
}

/// The backlog worker's call through the door: a sync, unattended call (no ask card, no unread
/// lock) that returns the agent and the turn the worker records, as its inline loop does.
#[cfg(target_os = "linux")]
pub fn worker_call(
    room: &Room,
    agent: &str,
    prompt: &str,
    access: Option<roomia_core::access::JobAccess>,
) -> Result<(String, Result<roomia_core::adapter::Turn>)> {
    let options = Options {
        access,
        background: Some(false),
        interactive: false,
        ..Default::default()
    };
    Ok(match call(room, agent, prompt, options) {
        Ok(result) => (
            result["agent"].as_str().unwrap_or(agent).to_owned(),
            Ok(roomia_core::adapter::Turn::from_job_result(&result)),
        ),
        Err(error) => (agent.to_owned(), Err(error)),
    })
}

/// The wait half of a sync call through the door: block until the job ends and return its
/// result as an inline call would, marking it read. A failed job is an error with the job's own
/// error text (no chair label in front), as the inline path returned it. Warnings the job added
/// while it ran (a role's token threshold on a failure) went to the runner's log; they are
/// printed here, where the inline adapter printed them, unless the call already showed them.
fn wait_submitted(jobs: &Jobs, started: &Value, shown: &[String]) -> Result<Value> {
    let id = started["id"].as_str().context("submitted job has no ID")?;
    let selector = format!("id {id}");
    // A worker timeout returns before any result read or acknowledgement. The detached
    // runner keeps its job and the backlog can move on to the next task.
    let finished = jobs.wait_finish(&selector, roomia_core::worker::job_wait_timeout())?;
    if matches!(
        finished["status"].as_str(),
        Some("done" | "blocked" | "review")
    ) {
        return jobs.result(&selector);
    }
    let failure = jobs.peek_result_with_note(&selector, None)?;
    let late = failure["warnings"].as_array().into_iter().flatten();
    for warning in late.filter_map(Value::as_str) {
        if !shown.iter().any(|known| known == warning) {
            eprintln!("Warning: {warning}");
        }
    }
    jobs.mark_selected_seen(&selector)?;
    anyhow::bail!("{}", finished["error"].as_str().unwrap_or("failed"))
}
