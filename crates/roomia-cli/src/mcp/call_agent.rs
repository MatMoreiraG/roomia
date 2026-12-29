use super::*;

pub(super) const ON_FINISH: &str = "\nOn your next interaction, report unread finishes together. Run awaitmail to wait for mail. The merge queue runs the checks.";

const OWN_ACCOUNT_WARNING: &str = "this call spends the leader's own quota";

/// Warning attached when a leader calls the account it runs on; calling one's own account no
/// longer requires a `reason`.
/// `called` may be the name the user chose for the account; `own_agents` are ids.
fn own_account_warning(
    own_agents: &[String],
    settings: &Settings,
    names: &Names,
    called: &str,
) -> Option<&'static str> {
    let id = instances::id(settings, names, called);
    own_agents
        .iter()
        .any(|agent| agent == id)
        .then_some(OWN_ACCOUNT_WARNING)
}

/// Leader instructions with the configured reporting rule and the live posture briefing.
pub(super) fn tool_call_agent(cx: &ToolContext<impl Fn(Option<Value>)>) -> Result<Value> {
    let (room, args, connection, write) = (cx.room, cx.args, cx.connection, cx.write);
    can_delegate()?;
    let (ask, reason) = cx.ask()?;
    let plan = calls::PlanMembership::from_mcp(&args["plan"], reason.as_deref())?;
    let model = args
        .get("model")
        .map(|_| cx.string("model").map(str::to_owned))
        .transpose()?;
    let model_reason = args
        .get("model_reason")
        .map(|_| cx.string("model_reason").map(str::to_owned))
        .transpose()?;
    let role_reason = args
        .get("role_reason")
        .map(|_| cx.string("role_reason").map(str::to_owned))
        .transpose()?;
    let caps_reason = args
        .get("caps_reason")
        .map(|_| cx.string("caps_reason").map(str::to_owned))
        .transpose()?;
    let conversation_reason = args
        .get("conversation_reason")
        .map(|_| cx.string("conversation_reason").map(str::to_owned))
        .transpose()?;
    let effort = args
        .get("effort")
        .map(|_| cx.string("effort").map(str::to_owned))
        .transpose()?;
    let estimated_effort = effort
        .as_deref()
        .and_then(|value| value.parse::<Effort>().ok());
    let preset = args
        .get("preset")
        .map(|_| cx.string("preset")?.parse::<CallPreset>())
        .transpose()?;
    let max_context = args
        .get("max_context")
        .map(|value| {
            value
                .as_u64()
                .context("max_context must be a whole number of tokens")
        })
        .transpose()?;
    let fresh = cx.flag("fresh")?;
    let allow_unknown_model = cx.flag("allow_unknown_model")?;
    let name = args.get("agent").map(|_| cx.string("agent")).transpose()?;
    let role = args
        .get("role")
        .map(|_| cx.string("role").map(str::to_owned))
        .transpose()?;
    let timeout = args
        .get("timeout")
        .map(|_| parse_duration(cx.string("timeout")?))
        .transpose()?;
    let estimate = args
        .get("estimate")
        .map(|value| {
            calls::validate_estimate(
                value
                    .as_f64()
                    .context("estimate must be a number of minutes")?,
            )
        })
        .transpose()?;
    let override_quota_prediction = args
        .get("override_quota_prediction")
        .map(|value| {
            value
                .as_bool()
                .context("override_quota_prediction must be a boolean")
        })
        .transpose()?
        .unwrap_or_default();
    let background = args
        .get("background")
        .map(|value| value.as_bool().context("background must be a boolean"))
        .transpose()?;
    let worktree = args
        .get("worktree")
        .map(|value| value.as_bool().context("worktree must be a boolean"))
        .transpose()?;
    let read_only = args
        .get("read_only")
        .map(|value| value.as_bool().context("read_only must be a boolean"))
        .transpose()?
        .unwrap_or_default();
    let report = args
        .get("report")
        .map(|value| value.as_bool().context("report must be a boolean"))
        .transpose()?
        .unwrap_or(true);
    let dry_run = args
        .get("dry_run")
        .map(|value| value.as_bool().context("dry_run must be a boolean"))
        .transpose()?
        .unwrap_or_default();
    let full_estimate = cx.flag("full_estimate")?;
    let continuation = args
        .get("continue")
        .map(|value| {
            serde_json::from_value(value.clone()).context("continue must be a boolean or job ID")
        })
        .transpose()?;
    let conversation = args
        .get("conversation")
        .map(|value| value.as_bool().context("conversation must be a boolean"))
        .transpose()?
        .unwrap_or_default();
    let from_saved = args
        .get("from_saved")
        .map(|value| {
            value
                .as_str()
                .filter(|id| !id.trim().is_empty())
                .map(|id| id.trim().to_owned())
                .context("from_saved must be a job ID")
        })
        .transpose()?;
    let worker = args
        .get("worker")
        .map(|value| {
            value
                .as_str()
                .map(str::to_owned)
                .context("worker must be a worker folder name")
        })
        .transpose()?;
    let number = |key: &str| {
        args.get(key)
            .map(|value| {
                value
                    .as_u64()
                    .and_then(|number| usize::try_from(number).ok())
                    .filter(|number| *number > 0)
                    .with_context(|| format!("{key} must be a number from 1"))
            })
            .transpose()
    };
    let menu = menu::Ask {
        category: args
            .get("category")
            .map(|value| {
                serde_json::from_value(value.clone())
                    .context("category must be build, analyze, document or plan")
            })
            .transpose()?,
        level: args
            .get("level")
            .map(|value| serde_json::from_value(value.clone()).context("level must be 1, 2 or 3"))
            .transpose()?,
        menu: args
            .get("menu")
            .map(|_| cx.string("menu").map(str::to_owned))
            .transpose()?,
        pick: number("pick")?,
        page: number("menu_page")?,
    };
    if !dry_run
        && let (Some(name), Some(role)) = (name.filter(|name| *name != "auto"), role.as_deref())
    {
        let policy = roles::Policy::load(room)?;
        let settings = Settings::load(room.path())?;
        let instance = instances::Instance::resolve(room, &settings, name)?;
        settings.validate_call_role(&policy, instance.name(), role)?;
    }
    let mut extra_warnings = Vec::new();
    if let Some(name) = name.filter(|name| *name != "auto")
        && let Ok((setup, _)) = briefing::estimate_inputs(room, connection.client().as_deref())
    {
        let own = setup
            .leader()
            .map(|leader| leader.agents.as_slice())
            .unwrap_or_default();
        let settings = Settings::load(room.path())?;
        if let Some(warning) = own_account_warning(own, &settings, &Names::load(), name) {
            extra_warnings.push(warning.to_owned());
        }
    }
    let trusted = connection.ensure_trust(room, write)?;
    let estimate_inputs = if matches!(
        continuation,
        Some(roomia_core::call_policy::Continue::Job(_))
    ) {
        None
    } else {
        briefing::estimate_inputs(room, connection.client().as_deref())
            .ok()
            .map(|(setup, costs)| (setup, costs, Utc::now()))
    };
    // Also refuses a field of the wrong type, and ignores the other arguments.
    let brief: Brief = serde_json::from_value(args.clone())
        .context("goal, limits, where and done must be strings, and decided a list of strings")?;
    let task = match args.get("task") {
        None => {
            ensure!(brief.has_goal(), "call_agent needs a task or a goal");
            ""
        }
        Some(_) => cx.string("task")?,
    };
    let paths: Vec<String> = args["paths"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    let access = match args.get("access") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let object = value
                .as_object()
                .context("access must be an object with edit, move and read arrays")?;
            let list = |key: &str| -> Result<Vec<String>> {
                match object.get(key) {
                    None | Some(Value::Null) => Ok(Vec::new()),
                    Some(value) => value
                        .as_array()
                        .with_context(|| format!("access.{key} must be an array of paths"))?
                        .iter()
                        .map(|item| {
                            item.as_str()
                                .map(str::to_owned)
                                .with_context(|| format!("access.{key} must be strings"))
                        })
                        .collect(),
                }
            };
            let workspace = room.workspace();
            roomia_core::access::JobAccess::declare(
                workspace.as_path(),
                list("edit")?,
                list("move")?,
                list("read")?,
            )?
        }
    };
    let expected_shell = args
        .get("expected_shell")
        .map(|value| {
            serde_json::from_value::<Vec<String>>(value.clone()).context(
                "expected_shell must be a list of command patterns, such as [\"cargo fmt*\"]",
            )
        })
        .transpose()?
        .unwrap_or_default();
    let shell_free = args
        .get("shell_free")
        .map(|_| cx.string("shell_free").map(str::to_owned))
        .transpose()?;
    let decision = (reason.is_some() || ask.session_hours.is_some()).then(|| {
        briefing::decision(
            estimate_inputs.as_ref().map(|(setup, _, _)| setup),
            ask,
            reason.as_deref(),
        )
    });
    let prompt = |room: &Room, request: &roomia_core::call_approval::Request| {
        connection.approve(room, request, write)
    };
    let full_task = brief.prompt(task);
    let result = calls::call(
        room,
        name.unwrap_or("auto"),
        task,
        calls::Options {
            brief,
            approval_prompt: (!connection.called_agent).then_some(&prompt),
            approvals: Default::default(),
            model,
            // A called agent that delegates is not a leader and gets no menu.
            leader: (!connection.called_agent).then_some(menu),
            exact: false,
            kept: None,
            model_reason,
            role_reason,
            caps_reason,
            conversation_reason,
            allow_unknown_model,
            role,
            effort,
            preset,
            max_context,
            fresh,
            estimate,
            override_quota_prediction,
            worktree,
            read_only,
            no_report: !report,
            packet: false,
            tier: cx.tier()?,
            kind: cx.kind()?,
            timeout,
            background: connection.client_call_seconds.map(|_| true).or(background),
            mcp: true,
            interactive: true,
            decision,
            continuation,
            conversation,
            from_saved,
            worker,
            plan,
            paths,
            access,
            dry_run,
            leader_session: (!connection.called_agent).then(|| connection.session.clone()),
            expected_shell,
            shell_free,
            shell_rule: true,
            extra_warnings,
        },
    );
    let result = result.map(|mut result| {
        if menu::is_menu(&result) {
            return result;
        }
        let names = Names::load();
        // A picked or kept model is only in the receipt.
        let model = args["model"]
            .as_str()
            .or_else(|| result["model"].as_str())
            .map(str::to_owned);
        if let Some((setup, costs, now)) = &estimate_inputs
            && let Some(agent) = result["agent"].as_str()
        {
            let settings = Settings::load(room.path()).ok();
            let general = roomia_core::settings::SettingsFile::load_default()
                .map(|file| file.settings().clone())
                .unwrap_or_default();
            let free = model.as_deref().and_then(|model| {
                (settings.as_ref()?.adapter(agent) == Some("opencode"))
                    .then(|| posture::is_free("opencode", None, Some(model)))
            });
            let model = model
                .as_deref()
                .or_else(|| settings.as_ref()?.default_model(agent, &general));
            let delegate = action_cost::Delegate {
                agent,
                name: names.show(agent),
                free,
                model,
                effort: estimated_effort
                    .or_else(|| preset?.effort_for(settings.as_ref()?.adapter(agent)?, model))
                    .or_else(|| settings.as_ref()?.effort(agent)),
            };
            let estimate = (dry_run || full_estimate)
                .then(|| action_cost::estimate(setup, costs, [delegate], &full_task, ask, *now));
            let summary = (!dry_run && result.get("cost_summary").is_none())
                .then(|| action_cost::summary(setup, costs, delegate, *now));
            if let Some(estimate) = estimate {
                result["cost_estimate"] = estimate.into();
            }
            if let Some(summary) = summary {
                result["cost_summary"] = summary.into();
            }
        }
        if let Some(agent) = result["agent"].as_str() {
            result["agent"] = names.show(agent).into();
        }
        if let Some(seconds) = connection.client_call_seconds
            && !dry_run
        {
            result["note"] = format!(
                "Runs in the background because this client stops a tool call after {seconds} seconds. \
                 Use awaitmail, then readmail and job_result."
            )
            .into();
        }
        result
    });
    if trusted || connection.sent_trust_notice.swap(true, Ordering::Relaxed) {
        return job_reply(result, false);
    }
    let notice = trust::notice(room);
    let mut result = job_reply(result.with_context(|| notice.clone()), false)?;
    let permissions = agent_roles(room)?;
    result["trust_notice"] = notice.into();
    result["ignored_settings"] = permissions["ignored_settings"].clone();
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calling_the_leaders_own_account_warns_without_requiring_a_reason() {
        let own = vec!["claude2".to_owned()];
        let settings = Settings::default();
        let names = Names::default();
        let check =
            |own: &[String], called| super::own_account_warning(own, &settings, &names, called);
        assert_eq!(
            check(&own, "claude2"),
            Some("this call spends the leader's own quota")
        );
        assert_eq!(check(&own, "copilot"), None);
        assert_eq!(check(&[], "claude2"), None);
    }

    #[test]
    fn calling_the_leaders_own_account_by_its_chosen_name_warns() {
        let own = vec!["claude2".to_owned()];
        let names = Names::from_pairs([("claude2", "work")]);
        assert_eq!(
            super::own_account_warning(&own, &Settings::default(), &names, "work"),
            Some("this call spends the leader's own quota")
        );
        // A room instance by that name wins over the account name, as in `call`.
        let settings =
            Settings::parse_at("[work]\nadapter = 'codex'\n", std::path::Path::new(".")).unwrap();
        assert_eq!(
            super::own_account_warning(&own, &settings, &names, "work"),
            None
        );
    }
}
