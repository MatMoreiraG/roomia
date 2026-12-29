use super::*;

/// Check model and role for one attempt and put effort and role limits on `config`. `None` leaves
/// a fallback out. The grant is missing only in a dry run whose primary was refused.
/// `requested_role` is the call's role, or junior when the expected_shell rule lowered it.
pub(super) fn authorize_attempt(
    cx: &CallContext,
    instance: &Instance,
    index: usize,
    config: &mut Config,
    options: &Options<'_>,
    requested_role: Option<&str>,
    dry: &mut Option<DryRun>,
) -> Result<Option<(Option<String>, Option<roles::Grant>)>> {
    let CallContext {
        task,
        ref settings,
        ref roles,
        ref test_request,
        ..
    } = *cx;
    let mut prepare = || -> Result<_> {
        let mut preview = dry.as_mut().filter(|_| index == 0);
        let adapter = instance.adapter().name();
        let plan = DryRun::check(
            preview.as_deref_mut(),
            refuse_model_above_plan(cx.settings_file.as_ref(), instance, config.model.as_deref()),
        )?;
        let choices = Choices::load(instance, settings);
        let model = DryRun::check(
            preview.as_deref_mut(),
            choices.model_warning(
                instance.name(),
                config.model.as_deref(),
                options.allow_unknown_model,
            ),
        )?;
        // A room reserved this agent for another room (#178): refuse with the reason the owner
        // room can act on. An explicit call and a reserved fallback both stop here.
        let reserved = DryRun::check(preview.as_deref_mut(), reservation_refusal(cx, instance))?;
        let mut valid = plan.is_some() && model.is_some() && reserved.is_some();
        let mut model_warning = model.flatten();
        let grant = settings
            .authorize_role(roles, instance.name(), adapter, requested_role)
            .inspect_err(|error| {
                if let Some(dry) = preview.as_deref_mut() {
                    dry.role_refusal = Some(format!("{error:#}"));
                }
            })?;
        if let Some(dry) = preview.as_deref_mut() {
            // Contract preflight reports locks even if some other check removes
            // the attempt. A locked role must never generate an approval request.
            dry.role = Some(grant.role);
            dry.role_refusal = roomia_core::contract::role_refusal(adapter, grant.role);
            valid &= dry.role_refusal.is_none() || grant.above.is_none();
        } else {
            refuse_locked_role(adapter, &grant)?;
        }
        valid &= DryRun::check(
            preview.as_deref_mut(),
            config.check_sandbox_settings(adapter, cx.room, settings, roles, grant.role),
        )?
        .is_some();
        valid &= DryRun::check(
            preview.as_deref_mut(),
            roomia_core::sandbox_ack::check_call(
                instance.name(),
                cx.room,
                settings,
                roles,
                grant.role,
            ),
        )?
        .is_some();
        // A fallback must already qualify for the requested role. Ask only for the primary.
        ensure!(
            index == 0 || grant.above.is_none(),
            "{}: role {} is above its highest role",
            instance.name(),
            grant.role
        );
        let role = grant.role.name();
        let cap = roles.of(grant.role);
        if let Some(requested) = options
            .effort
            .as_deref()
            .or_else(|| config.effort.map(Effort::name))
        {
            if ignores_effort(
                instance.adapter().name(),
                config.model.as_deref(),
                requested,
            ) {
                let note = format!(
                    "{}: ignored effort {requested}. This model has no separate effort setting.",
                    instance.name()
                );
                model_warning = Some(match model_warning {
                    Some(warning) => format!("{warning}\n{note}"),
                    None => note,
                });
            } else {
                config.effort = DryRun::check(
                    preview,
                    choices.effort(
                        instance.name(),
                        config.model.as_deref(),
                        role,
                        cap.max_effort,
                        requested,
                    ),
                )?;
                valid &= config.effort.is_some();
            }
        }
        config.apply_role(adapter, role, cap)?;
        Ok((model_warning, valid.then_some(grant)))
    };
    let (model_warning, grant) = match prepare() {
        Ok(result) => result,
        Err(error) if index == 0 => {
            let note = requested_role.map(roles::current_name).and_then(|role| {
                review_role_note(
                    settings,
                    roles,
                    instance.name(),
                    role,
                    task,
                    options.kind.as_deref(),
                    &options.paths,
                )
            });
            let error = match note {
                Some(note) => error.context(note),
                None => error,
            };
            // A dry run goes on to the quota check, to report every refusal at once.
            let Some(dry) = dry.as_mut() else {
                return Err(error);
            };
            dry.refuse(&error);
            (None, None)
        }
        Err(_) => return Ok(None),
    };
    // The role after every default and downgrade.
    let resolved = grant
        .as_ref()
        .map(|grant| grant.role)
        .or_else(|| dry.as_ref().filter(|_| index == 0).and_then(|dry| dry.role));
    // Junior and senior calls declare their file access (#227), before any card or spend.
    if let Some(role) = resolved
        && let Err(error) = roomia_core::access::require(role, options.access.as_ref())
    {
        if index != 0 {
            return Ok(None);
        }
        match dry.as_mut() {
            Some(dry) => dry.refuse(&error),
            None => return Err(error),
        }
    }
    if let Some(line) = test_request
        && resolved.is_some_and(|role| matches!(role, Role::Operator | Role::Contributor))
    {
        // A routed fallback must also be allowed to take this prompt in its own role.
        if index != 0 {
            return Ok(None);
        }
        let error = anyhow::anyhow!(
            "The merge queue runs this room's tests when the job finishes and \
                 sends failures back to the agent. Remove the request to run tests or clippy \
                 from the task. Ask for cargo fmt only. Test counts come from the merge record \
                 in job_result.\nThe offending line is \"{line}\""
        );
        match dry.as_mut() {
            Some(dry) => dry.refuse(&error),
            None => return Err(error),
        }
    }
    Ok(Some((model_warning, grant)))
}

/// Refuse an explicit call whose primary agent is at a cap or limit.
pub(super) fn check_primary_quota(
    cx: &CallContext,
    instance: &Instance,
    quota: &Quota,
    forecast: QuotaForecast,
    config: &Config,
    now: DateTime<Utc>,
    dry: &mut Option<DryRun>,
) -> Result<()> {
    let caps = quota.check_caps(forecast.for_dispatch(config.override_quota_prediction), now);
    let limits = if cx.strict {
        check_quota(quota)
    } else {
        quota.check_limited()
    };
    if let Some(warning) = quota.limits.warning() {
        eprintln!("Warning: {warning}");
    }
    for check in [caps, limits] {
        DryRun::check(
            dry.as_mut(),
            providers::agy::quota_refusal(check, instance.adapter()),
        )?;
    }
    Ok(())
}

/// Add what this attempt's quota reading says; a fallback's warning names itself as one.
pub(super) fn add_quota_warnings(
    quota_warnings: &mut Vec<String>,
    index: usize,
    quota: &Quota,
    forecast: QuotaForecast,
    now: DateTime<Utc>,
    options: &Options<'_>,
) {
    quota_warnings.extend(
        quota
            .call_warnings(options.estimate, forecast.five_hour, now)
            .into_iter()
            .map(|warning| {
                if index == 0 {
                    warning
                } else {
                    format!("If used as a fallback, {warning}")
                }
            }),
    );
    if let Some(warning) = quota.weekly_call_warning(forecast.weekly, now) {
        let warning = if index == 0 {
            warning
        } else {
            format!("If used as a fallback, {warning}")
        };
        quota_warnings.push(warning);
    }
}

/// Preflight (comms C12): the explicit agent's commands and login, its quota reading and,
/// for a call in its own checkout, the room checkout. An explicit call whose agent is
/// missing or logged out is refused here, before a job record exists; auto routing already
/// picks among installed agents. Also returns whether the primary attempt uses a checkout.
pub(super) fn run_preflight(
    cx: &CallContext,
    agents: &[Instance],
    planned: &PlannedAttempts,
    options: &Options<'_>,
    dry: &mut Option<DryRun>,
) -> Result<(Vec<crate::preflight::Check>, bool)> {
    let CallContext {
        room,
        task,
        ref policy,
        ref roles,
        auto,
        ..
    } = *cx;
    let checked = !auto;
    let PlannedAttempts {
        attempts,
        primary_quota,
        ..
    } = planned;
    let primary_worktree = attempts
        .first()
        .is_some_and(|attempt| uses_worktree(roles, policy, &attempt.config));
    // The reading of the model the call will use, like the check above.
    let preflight_quota = primary_quota.as_ref().map(|quota| {
        quota.for_model(
            attempts
                .first()
                .and_then(|attempt| attempt.config.model.as_deref()),
        )
    });
    let mut preflight = crate::preflight::checks(
        room,
        &agents[0],
        preflight_quota.as_ref(),
        // `git status` on every call is not worth it: a dirty checkout only parks the merge.
        primary_worktree && options.dry_run,
    );
    // The adapter's contract binds routed calls too: the adapter would fail the job anyway.
    let primary = match dry.as_ref() {
        Some(dry) => dry
            .role
            .map(|role| (agents[0].adapter(), Some(role.name()))),
        None => attempts
            .first()
            .map(|first| (first.agent, first.config.role.as_deref())),
    };
    if let Some((agent, role)) = primary {
        preflight.insert(
            0,
            crate::preflight::contract_check(agent, role, roles, task),
        );
    }
    // A project the sandbox hides, routed calls included: reported first, the rest depends on it.
    if let Some(first) = attempts.first()
        && let Some(check) =
            crate::preflight::hidden_project_check(room, first.agent, &first.config)
    {
        preflight.insert(0, check);
    }
    // A linked CLI configuration the sandbox can't protect, routed calls included.
    if let Some(first) = attempts.first() {
        preflight.extend(crate::preflight::linked_config_check(
            room,
            first.agent,
            &first.config,
        ));
    }
    // A local call the machine cannot run now (battery, lid, heat) is refused before a job record
    // exists, so it never shows as a failed job. The backlog worker waits for the machine instead.
    // Checked before the preflight refusals: it is the more specific reason.
    if !auto
        && let Some(first) = attempts.first()
        && first.agent == Agent::Local
        && !roomia_core::adapters::Local(first.config.clone()).available(room)
    {
        let error = anyhow::Error::new(roomia_core::adapters::local::LocalPowerUnavailable)
            .context(
                "local model unavailable now; no job was started. Queue the task with \
                 `roomia backlog add --agent local` and the worker runs it once the machine allows",
            );
        match dry.as_mut() {
            Some(dry) => dry.refuse(&error),
            None => return Err(error),
        }
    }
    for check in preflight.iter().filter(|check| {
        check.refuses()
            && (checked || matches!(check.check, "contract" | "cli_config" | "project_path"))
    }) {
        let error = anyhow::anyhow!("{}; no job was started", check.detail);
        match dry.as_mut() {
            Some(dry) => dry.refuse(&error),
            None => return Err(error),
        }
    }
    Ok((preflight, primary_worktree))
}

/// The refusal text: names the models the Free plan accepts and points at the agent manual.
fn model_refusal(account: &str, adapter: &str, model: &str, plan: &str) -> String {
    let why = roomia_core::agent_limits::model_lock(adapter, plan, model)
        .map(|limit| format!(" {}", limit.reason))
        .unwrap_or_default();
    let free = roomia_core::plans::free_models(adapter);
    let accepted = match adapter {
        "copilot" => " Retry with model: auto and omit effort.".to_owned(),
        _ if !free.is_empty() => format!(
            " Accepted on the Free plan: {}. Retry with model: {}.",
            free.join(", "),
            free[0]
        ),
        _ => String::new(),
    };
    format!(
        "{account}: model {model} is not available on its Free plan. Pick another model or an \
         agent whose plan includes it; no job was started.{why}{accepted} Read the manual first: \
         agent_manual for {adapter}."
    )
}

/// A role that `agent_limits` locks for the agent (above its highest one, or the fallback role
/// when the senior role is disabled) cannot work, so it is refused
/// before any approval or spend; the reason is the table's.
fn refuse_locked_role(adapter: &str, grant: &roles::Grant) -> Result<()> {
    if let Some(reason) = roomia_core::contract::role_refusal(adapter, grant.role) {
        anyhow::bail!("{reason} No job was started.");
    }
    Ok(())
}

/// Refuses a model the account's plan cannot use, before a chair or a worktree is taken. The
/// rule is `plans::refused_on_plan`: a model the research does not list goes through.
pub(crate) fn refuse_model_above_plan(
    settings: Option<&SettingsFile>,
    instance: &Instance,
    model: Option<&str>,
) -> Result<()> {
    let (Some(settings), Some(model)) = (settings, model) else {
        return Ok(());
    };
    let account = instance.account_name();
    let adapter = instance.adapter().name();
    let plan = roomia_core::plans::plan_label_in(settings, account, Some(adapter));
    if let Some(plan) =
        plan.filter(|plan| roomia_core::plans::refused_on_plan(plan, adapter, model))
    {
        anyhow::bail!(model_refusal(account, adapter, model, &plan));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_locked_role_above_the_ceiling_is_refused_with_the_table_reason() {
        let above = roles::Grant {
            role: roles::Role::Operator,
            above: Some(roles::Role::Viewer),
        };
        let error = refuse_locked_role("local", &above).unwrap_err().to_string();
        assert!(error.contains("no tools") && error.contains("agent_manual for local"));
        assert!(refuse_locked_role("codex", &above).is_ok());
        assert!(refuse_locked_role("agy", &above).is_ok());
        let inside = roles::Grant {
            role: roles::Role::Viewer,
            above: None,
        };
        assert!(refuse_locked_role("local", &inside).is_ok());
    }

    #[test]
    fn a_fallback_role_locked_for_devin_is_refused_up_front() {
        let locked = roles::Role::ALL
            .into_iter()
            .find(|role| roomia_core::contract::role_refusal("devin", *role).is_some())
            .expect("devin locks a role");
        let grant = roles::Grant {
            role: locked,
            above: None,
        };
        let error = refuse_locked_role("devin", &grant).unwrap_err().to_string();
        assert!(error.contains("No job was started."));
    }
    #[test]
    fn model_refusal_names_free_models_and_the_manual() {
        assert!(roomia_core::plans::refused_on_plan(
            "Free",
            "devin",
            "swe-2-flash-high"
        ));
        let text = model_refusal("devin", "devin", "swe-2-flash-high", "Free");
        assert!(text.contains("Accepted on the Free plan: swe-2-flash, swe-2-flash-medium."));
        assert!(text.contains("Read the manual first: agent_manual for devin."));
        assert!(text.contains("Retry with model: swe-2-flash."));
        assert!(model_refusal("copilot", "copilot", "gpt", "Free").contains("model: auto"));
        let other = model_refusal("claude", "claude", "x", "Free");
        assert!(!other.contains("Accepted on the Free plan"));
        assert!(other.contains("agent_manual for claude."));
    }
}
