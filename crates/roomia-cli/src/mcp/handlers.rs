use super::*;

pub(super) fn tool_backlog_approve(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, connection, write) = (cx.room, cx.connection, cx.write);
    human_command()?;
    let file = cx.string("file")?;
    ensure!(
        connection.ensure_trust(room, write)?,
        "{}",
        trust::notice(room)
    );
    let approved = worker::approve_with(room, file, |preview| {
        let question = format!(
            "Approve these backlog tasks in {}?\n{preview}",
            room.workspace().display()
        );
        match connection.ask(&question, write) {
            Some(answer) => Ok(answer),
            None => bail!(
                "needs approval: run roomia --room {} backlog approve {}",
                shell_quote(&room.path().to_string_lossy()),
                shell_quote(file)
            ),
        }
    })?;
    Ok(json!({"approved": approved}))
}

pub(super) fn tool_handoff_done(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, args) = (cx.room, cx.args);
    human_command()?;
    ensure!(
        args.as_object().is_some_and(|args| args.is_empty()),
        "handoff_done takes no arguments"
    );
    let unread = unread_jobs(
        room,
        &ViewOptions {
            now: Utc::now(),
            mode: ViewMode::ReadOnly,
            progress_bytes: 0,
        },
    )?;
    if !unread.is_empty() {
        let ids = unread
            .iter()
            .map(|job| job.id.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        bail!("Finished jobs are unread ({ids}). Read and dismiss them before handoff_done.");
    }
    leader_switch::mark_ready(room)?;
    Ok(json!({"ok": true}))
}

pub(super) fn tool_route(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, connection) = (cx.room, cx.connection);
    let task = cx.string("task")?;
    let decision = route_task(
        room,
        task,
        cx.tier()?,
        cx.kind()?.as_deref(),
        &Settings::load(room.path())?,
    )?;
    let picks: Vec<_> = decision
        .ranked
        .iter()
        .take(2)
        .map(|candidate| candidate.agent.as_str())
        .collect();
    let (ask, _) = cx.ask()?;
    let estimate = briefing::estimate(room, connection.client().as_deref(), &picks, task, ask);
    let mut value = serde_json::to_value(decision.shown(&Names::load()))?;
    if let Ok(estimate) = estimate {
        value["cost_estimate"] = estimate.into();
    }
    Ok(value)
}

pub(super) fn tool_plan(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, args, connection) = (cx.room, cx.args, cx.connection);
    if args.get("id").is_some() {
        ensure!(
            args.get("goal").is_none() && args.get("paths").is_none(),
            "pass either id (to read a plan) or goal and paths (to propose one)"
        );
        let plan = roomia_core::plan::Plan::load(room.path(), cx.string("id")?)?;
        return crate::plan::status(room, &plan);
    }
    let paths: Vec<String> = args["paths"]
        .as_array()
        .context("paths must be an array of files or folders")?
        .iter()
        .map(|path| {
            path.as_str()
                .map(str::to_owned)
                .context("paths must be strings")
        })
        .collect::<Result<Vec<_>>>()?;
    let max_tasks = args
        .get("max_tasks")
        .map(|value| {
            value
                .as_u64()
                .and_then(|max| usize::try_from(max).ok())
                .context("max_tasks must be a positive integer")
        })
        .transpose()?;
    let client = connection.client();
    let plan = crate::plan::propose(
        room,
        crate::plan::Request {
            goal: cx.string("goal")?,
            paths: &paths,
            tier: cx.tier()?,
            kind: cx.kind()?,
            max_tasks,
            client: client.as_deref(),
        },
    )?;
    crate::plan::proposal_json(room, &plan)
}

pub(super) fn tool_plan_dispatch(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, args, connection, write) = (cx.room, cx.args, cx.connection, cx.write);
    can_delegate()?;
    let tasks = args
        .get("tasks")
        .map(|value| {
            value
                .as_array()
                .context("tasks must be an array of task numbers")?
                .iter()
                .map(|n| {
                    n.as_u64()
                        .and_then(|n| usize::try_from(n).ok())
                        .context("tasks must be task numbers")
                })
                .collect::<Result<Vec<_>>>()
        })
        .transpose()?;
    let agents = args
        .get("agents")
        .map(|value| {
            value
                .as_object()
                .context("agents must map task numbers to agents")?
                .iter()
                .map(|(n, agent)| {
                    Ok((
                        n.parse::<usize>()
                            .with_context(|| format!("invalid task number {n:?}"))?,
                        agent
                            .as_str()
                            .context("agents must map task numbers to agent names")?
                            .to_owned(),
                    ))
                })
                .collect::<Result<_>>()
        })
        .transpose()?
        .unwrap_or_default();
    connection.ensure_trust(room, write)?;
    let prompt = |room: &Room, request: &roomia_core::call_approval::Request| {
        connection.approve(room, request, write)
    };
    crate::plan::dispatch(
        room,
        cx.string("id")?,
        crate::plan::Dispatch {
            tasks,
            agents,
            mcp: true,
            unattended: false,
            approval_prompt: (!connection.called_agent).then_some(&prompt),
        },
    )
}

pub(super) fn tool_quota(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, args) = (cx.room, cx.args);
    let settings = Settings::load(room.path())?;
    let name = args.get("agent").map(|_| cx.string("agent")).transpose()?;
    let agents = instances::quota_instances(room.path(), &settings, name)?;
    refresh_quotas(room.path(), &room.workspace(), &settings, &agents)?;
    let refresh = args
        .get("refresh")
        .map(|value| value.as_bool().context("refresh must be a boolean"))
        .transpose()?
        .unwrap_or(false);
    let refreshed = refresh.then(|| {
        refresh_accounts(
            room.path(),
            &room.workspace(),
            &settings,
            &agents,
            name.is_some(),
            false,
        )
    });
    let now = Utc::now();
    let names = Names::load();
    let quotas: Vec<_> = instances::quotas(room.path(), &settings, &agents)?
        .into_iter()
        .map(|group| AccountQuota::with_names(group, &names))
        .collect();
    let mut reply = json!({"quotas": view_json::quotas_json(&quotas, now)});
    if let Some(lines) = refreshed {
        reply["refresh"] = json!(lines);
    }
    Ok(reply)
}

pub(super) fn tool_profile_change(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, args, connection) = (cx.room, cx.args, cx.connection);
    ensure!(
        env::var_os("ROOMIA_ROLE").is_none(),
        "only the room's leader may change a room setting"
    );
    let by = connection.client().map_or_else(
        || "leader".to_owned(),
        |client| format!("leader ({client})"),
    );
    let value = args.get("value").context("value is required")?;
    let change = roomia_core::profile::leader::change(
        room.path(),
        cx.string("setting")?,
        roomia_core::profile::leader::value_from_json(value)?,
        cx.string("reason")?,
        &by,
    )?;
    Ok(json!({
        "changed": change,
        "log": room.path().join(roomia_core::profile::leader::LOG),
    }))
}

pub(super) fn tool_session_note(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, args) = (cx.room, cx.args);
    ensure!(
        env::var_os("ROOMIA_ROLE").is_none(),
        "only the room's leader writes session notes"
    );
    let section = |key: &str| -> Result<Option<String>> {
        args.get(key)
            .map(|_| cx.string(key).map(str::to_owned))
            .transpose()
    };
    let sections = roomia_core::vault::LeaderSections {
        asked: section("asked")?,
        done: section("done")?,
        went_wrong: section("went_wrong")?,
        learned: section("learned")?,
        decisions: section("decisions")?,
        left: section("left")?,
    };
    Ok(json!({"path": crate::lead::session_note(room, sections)?}))
}

pub(super) fn tool_vault_log(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, args) = (cx.room, cx.args);
    let option = |key: &str| -> Result<Option<String>> {
        args.get(key)
            .map(|_| cx.string(key).map(str::to_owned))
            .transpose()
    };
    let (agent, about, outcome, since) = (
        option("agent")?,
        option("about")?,
        option("outcome")?,
        option("since")?,
    );
    Ok(json!(vault::log(
        room,
        &roomia_core::vault::retrieve::LogFilter {
            agent: agent.as_deref(),
            about: about.as_deref(),
            outcome: outcome.as_deref(),
            since: since.as_deref(),
        },
    )?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomia_core::quota::Window;

    #[test]
    fn quota_json_names_range_units() {
        let now = Utc::now();
        let quota = Quota {
            agent: "agy".into(),
            windows: vec![Window {
                name: "Weekly".into(),
                used: Reading::Range(80.0, 90.0),
                resets_at: None,
                read_at: Some(now),
                credits: None,
            }],
            limits: Default::default(),
            plan: None,
            error: None,
        };
        assert_eq!(
            view_json::quota_json(&quota, now)["windows"][0]["used"],
            json!({"kind": "range", "used_percent_low": 80.0, "used_percent_high": 90.0, "estimate": true})
        );
    }

    #[test]
    fn quota_json_reports_local_reset_and_stale_reading() {
        let now = DateTime::from_timestamp_secs(1_800_000_000).unwrap();
        let reset = now + chrono::TimeDelta::hours(3);
        let quota = Quota {
            agent: "codex".into(),
            windows: vec![Window {
                name: "5 h".into(),
                used: Reading::Exact(70.0),
                resets_at: Some(reset),
                read_at: Some(now - chrono::TimeDelta::hours(2)),
                credits: None,
            }],
            limits: Default::default(),
            plan: None,
            error: None,
        };
        let value = view_json::quota_json(&quota, now);
        let window = &value["windows"][0];
        assert_eq!(window["resets_at"], json!(reset));
        assert_eq!(
            window["resets_at_local"],
            json!(reset.with_timezone(&Local))
        );
        assert_eq!(window["resets_in"], 10_800);
        let display = window["display"].as_str().unwrap();
        assert!(display.contains(&format!("resets {} local", posture::reset_time(reset, now))));
        assert!(display.contains("stale reading"));
        assert_eq!(window["stale"], true);
    }

    #[test]
    fn ninety_second_reading_is_displayed_stale_but_not_warned_for_refresh() {
        let now = DateTime::from_timestamp_secs(1_800_000_000).unwrap();
        let quota = Quota {
            agent: "codex".into(),
            windows: vec![Window {
                name: "5 h".into(),
                used: Reading::Exact(40.0),
                resets_at: Some(now + chrono::TimeDelta::hours(3)),
                read_at: Some(now - chrono::TimeDelta::seconds(90)),
                credits: None,
            }],
            limits: Default::default(),
            plan: None,
            error: None,
        };
        assert!(quota.call_warnings(None, None, now).is_empty());
        let value = view_json::quota_json(&quota, now);
        let window = &value["windows"][0];
        assert_eq!(window["age_seconds"], 90);
        assert_eq!(window["stale"], true);
        assert!(
            window["display"]
                .as_str()
                .unwrap()
                .contains("stale reading")
        );
    }
}
