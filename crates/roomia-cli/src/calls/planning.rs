use super::*;

/// The attempts of a call and what building them found out.
pub(super) struct PlannedAttempts {
    pub(super) attempts: Vec<Attempt>,
    pub(super) quota_warnings: Vec<String>,
    pub(super) background: bool,
    pub(super) total: Duration,
    pub(super) primary_quota: Option<Quota>,
    /// What the expected_shell rule did to the primary attempt.
    pub(super) shell: ShellNote,
    /// The primary's reasons for going above a limit, by kind.
    pub(super) above_reasons: BTreeMap<String, String>,
}

/// Decide a call by the marks of the model and effort it names. A value marked ask needs the
/// written `reason`; with one the call runs at once and no approval card opens.
fn check_model_permissions(
    settings: &GeneralSettings,
    account: &str,
    model: Option<&str>,
    effort: Option<&str>,
    reason: Option<&str>,
) -> Result<()> {
    let needs = match model_verdict(settings, account, model, effort) {
        CallVerdict::Refuse { reason } => anyhow::bail!(reason),
        CallVerdict::Ask { reason: needs } if reason.is_none() => needs,
        CallVerdict::Direct | CallVerdict::Ask { .. } => return Ok(()),
    };
    let direct = direct_models(settings, account);
    let direct = if direct.is_empty() {
        String::new()
    } else {
        format!(
            "\nModels of {account} marked direct: {}.",
            direct.join(", ")
        )
    };
    anyhow::bail!(
        "{needs} Add `model_reason` with one or two lines explaining why this is needed.{direct}"
    )
}

/// Whether a call above a limit still needs the approval card: not when the limit is fixed
/// (refused before this is asked) or when its mode takes the written reason.
fn needs_card(mode: AboveDefault, reason: Option<&str>) -> bool {
    match mode {
        AboveDefault::Deny => false,
        AboveDefault::Ask => true,
        AboveDefault::Reason => reason.and_then(clean_model_reason).is_none(),
    }
}

/// The refusal of a call above a limit whose mode is `deny`.
fn fixed_refusal(agent: &str, kind: &str, what: String) -> String {
    format!(
        "{agent}: {what}, and above_default {kind} is deny for it in settings.json: the limit is \
         fixed, so no reason or approval changes it. Call it within the limit."
    )
}

/// The first of the role and time limit the call goes above whose mode is `deny`.
fn refused_above(
    agent: &str,
    modes: AboveModes,
    grant: Option<&roles::Grant>,
    caps: Option<&CapsAbove>,
) -> Option<String> {
    if modes.role == AboveDefault::Deny
        && let Some(grant) = grant
        && let Some(ceiling) = grant.above
    {
        let what = format!("role {} is above its highest role {ceiling}", grant.role);
        return Some(fixed_refusal(agent, "role", what));
    }
    if modes.caps == AboveDefault::Deny
        && let Some(above) = caps
    {
        let what = format!(
            "timeout {} is above the {} role's default time limit {}",
            above.requested_text(),
            above.role,
            above.limit_text()
        );
        return Some(fixed_refusal(agent, "caps", what));
    }
    None
}

/// Build one attempt per agent that may take the call. The primary's refusals are the call's;
/// a fallback that does not qualify is left out.
pub(super) fn plan_attempts(
    cx: &CallContext,
    agents: &[Instance],
    options: &Options<'_>,
    budgets: &Budgets,
    quota_mode: roomia_core::view::Mode,
    dry: &mut Option<DryRun>,
) -> Result<PlannedAttempts> {
    let CallContext {
        room,
        task,
        ref settings,
        ref policy,
        ref jobs,
        auto,
        level,
        ..
    } = *cx;
    // An explicit call is checked the same way from the CLI and from MCP.
    let checked = !auto;
    // A level 1 or 2 task may move to a second agent after any failure; a level 3 one only after a
    // usage limit.
    let count = if options.mcp && level != Level::Three {
        2
    } else {
        1
    };
    let measured = |instance: &Instance| matches!(instance.adapter(), Agent::Claude | Agent::Codex);
    let read_ahead = |instance: &Instance| reads_quota_ahead(instance.adapter());
    // Read after the attempt's model is known: a call naming another provider's model must not be
    // held by OpenCode's own free window.
    let mut primary_quota: Option<Quota> = None;
    let quota_history = agents
        .iter()
        .any(measured)
        .then(|| jobs.quota_history())
        .transpose()?;
    let mut quota_warnings = Vec::new();
    let mut background = false;
    let mut total = Duration::ZERO;
    let mut attempts = Vec::new();
    let mut primary_shell = ShellNote::default();
    let mut above_reasons = BTreeMap::new();
    let mut ordinary = 0;
    let reason = written_reason(options);
    let fallback;
    let general = match &cx.settings_file {
        Some(file) => file.settings(),
        None => {
            fallback = GeneralSettings::default();
            &fallback
        }
    };
    for (index, instance) in agents.iter().enumerate() {
        let (mut config, mode) = config(instance.name(), options, settings, policy, general);
        instance.configure(&mut config);
        let kept = kept_model(cx, options, instance);
        if let Some(kept) = kept {
            config.model = Some(kept.model.clone());
            config.effort = kept.effort;
        }
        let adapter = instance.adapter().name();
        let (shell, role) = shell_role(settings, &cx.roles, options, instance.name(), adapter);
        // A role that is refused is reported below, by the normal role check.
        let called = settings
            .authorize_role(&cx.roles, instance.name(), adapter, role)
            .map_or(Role::Viewer, |grant| grant.role);
        match worker_folders::for_call(
            instance.adapter(),
            &config,
            called,
            room,
            cx.roles.trusted,
            options.worker.as_deref(),
            LoginCheck::UseCache,
        ) {
            Ok(worker) => config.worker = Some(worker),
            Err(_) if index != 0 => continue,
            Err(error) => DryRun::refuse_or_fail(dry, error)?,
        }
        if !Config::takes_effort(adapter, config.model.as_deref()) {
            config.effort = None;
        }
        let mut preset_effort = apply_preset(&mut config, instance, settings, options);
        if options.exact && options.effort.is_none() {
            // The row left the effort to the CLI, so neither a default nor the preset sets one.
            config.effort = None;
            preset_effort = None;
        }
        if let Some(limit) = options.max_context {
            config.sessions.max_context = limit;
        }
        // Refused before any card or spend. A named job has one agent, so no fallback gets here.
        if let Some(refusal) = max_context_refusal(cx, options, adapter, &config) {
            let error = anyhow::anyhow!(refusal);
            DryRun::refuse_or_fail(dry, error)?;
        }
        // A preset's effort counts as a requested level.
        let requested_effort = options
            .effort
            .as_deref()
            .filter(|level| !ignores_effort(adapter, config.model.as_deref(), level))
            .or_else(|| preset_effort.map(Effort::name));
        let modes = general.above_modes(instance.name(), instance.account_name());
        // The model of an earlier job needs no new reason, but a block since then holds.
        let blocked = kept.and_then(|kept| {
            let effort = kept.effort.map(Effort::name);
            let account = instance.account_name();
            match model_verdict(general, account, Some(&kept.model), effort) {
                CallVerdict::Refuse { reason } => Some(anyhow::anyhow!(
                    "{reason} It is what job {} ran on; name another model.",
                    kept.id
                )),
                CallVerdict::Direct | CallVerdict::Ask { .. } => None,
            }
        });
        let allowed = check_model_permissions(
            general,
            instance.account_name(),
            options.model.as_deref(),
            requested_effort,
            reason.as_deref(),
        );
        if let Err(error) = blocked.map_or(allowed, Err) {
            if index != 0 {
                continue;
            }
            DryRun::refuse_or_fail(dry, error)?;
        }
        if index == 0 {
            primary_quota = (checked || read_ahead(instance)).then(|| {
                instance.quota_for_call(
                    room.path(),
                    settings,
                    budgets,
                    quota_mode,
                    config.model.as_deref(),
                )
            });
        }
        if index == 0 {
            if let Some(dry) = dry.as_mut() {
                dry.shell = shell.clone();
            }
            primary_shell = shell;
        }
        let Some((model_warning, grant)) =
            authorize_attempt(cx, instance, index, &mut config, options, role, dry)?
        else {
            continue;
        };
        let caps_above = grant.as_ref().and_then(|grant| {
            timeout_above_role_limit(
                grant.role.name(),
                cx.roles.of(grant.role).max_time,
                options.timeout,
            )
        });
        // A fallback has no card of its own, so one that would need a caps approval is left out,
        // as a fallback that fails the model or effort check is.
        if index != 0
            && caps_above.is_some()
            && (modes.caps == AboveDefault::Deny
                || needs_card(modes.caps, options.caps_reason.as_deref()))
        {
            continue;
        }
        // Refused before the quota card, so the user is not asked about a call that cannot run.
        if let Some(refusal) =
            refused_above(instance.name(), modes, grant.as_ref(), caps_above.as_ref())
        {
            if index != 0 {
                continue;
            }
            match dry.as_mut() {
                Some(dry) => dry.refuse(&anyhow::anyhow!(refusal)),
                None => anyhow::bail!(refusal),
            }
        }
        // A completed chair takes a new call with its own approvals. The separate
        // conversation path never plans an attempt here.
        let role_card = grant.as_ref().is_some_and(|grant| grant.above.is_some())
            && needs_card(modes.role, options.role_reason.as_deref());
        let caps_card =
            caps_above.is_some() && needs_card(modes.caps, options.caps_reason.as_deref());
        let fallback_quota = (index != 0 && read_ahead(instance)).then(|| {
            instance.quota_for_call(
                room.path(),
                settings,
                budgets,
                quota_mode,
                config.model.as_deref(),
            )
        });
        let quota = if index == 0 {
            primary_quota.as_ref()
        } else {
            fallback_quota.as_ref()
        };
        if let Some(quota) = quota {
            let quota = quota.for_model(config.model.as_deref());
            let now = Utc::now();
            let forecast = quota_history
                .as_ref()
                .map_or_else(Default::default, |history| {
                    history.forecast(instance.adapter().name(), &config)
                });
            // Auto can fall back if an attempt is refused. The adapter rechecks at dispatch.
            if index == 0 && checked {
                check_primary_quota(cx, instance, &quota, forecast, &config, now, dry)?;
            }
            if index == 0 {
                let forecast = forecast.for_dispatch(config.override_quota_prediction);
                config.quota_approved = match dry.as_mut() {
                    Some(dry) => {
                        dry_ask(dry, instance, &quota, forecast, now, options)?;
                        false
                    }
                    None => approve_at_ask(room, instance, &quota, forecast, now, task, options)?,
                };
            }
            add_quota_warnings(&mut quota_warnings, index, &quota, forecast, now, options);
        }
        // Only the primary preview continues to quota after a failed check.
        let Some(grant) = grant else {
            continue;
        };
        // Asked last, so the user is not asked about a call that something else refuses.
        if let Some(ceiling) = grant.above {
            if role_card {
                approve_role(
                    room,
                    instance,
                    grant.role,
                    ceiling,
                    task,
                    options,
                    dry.as_mut(),
                )?;
            }
            config.role_approved = true;
        }
        if let Some(above) = &caps_above
            && caps_card
        {
            approve_caps(room, instance, above, task, options, dry.as_mut())?;
        }
        // The reasons that took the call above a limit are kept with the job.
        if index == 0 {
            for (kind, above, reason) in [
                ("role", grant.above.is_some(), &options.role_reason),
                ("caps", caps_above.is_some(), &options.caps_reason),
            ] {
                if above && let Some(reason) = reason.as_deref().and_then(clean_model_reason) {
                    above_reasons.insert(kind.to_owned(), reason);
                }
            }
        }
        if let Some(warning) = budgets.warning(instance.account_name())
            && !quota_warnings.iter().any(|existing| existing == warning)
        {
            quota_warnings.push(warning.to_owned());
        }
        let limit_only = ordinary >= count;
        if !limit_only
            && (index == 0 || policy.account_failover || instance.adapter() != agents[0].adapter())
        {
            ordinary += 1;
            background |= policy.background(mode, config.hard_timeout);
            total = total.saturating_add(config.hard_timeout);
        }
        let mut reply = None;
        if let Some(Continue::Job(job)) = &options.continuation {
            match config.finished_session(
                room,
                adapter,
                job,
                cx.reply_session.as_deref(),
                options.fresh,
            ) {
                Ok(session) => {
                    reply = Some(ReplyTarget {
                        session,
                        fresh: options.fresh,
                        context_override: options.max_context.is_some() || options.preset.is_some(),
                        explicit_timeout: options.timeout.is_some(),
                        explicit_model: options.model.is_some(),
                        explicit_effort: requested_effort.is_some(),
                        allow_unknown_model: options.allow_unknown_model,
                        packet: options.packet,
                        role_card,
                        caps_card,
                    })
                }
                Err(error) => DryRun::refuse_or_fail(dry, error)?,
            }
        }
        attempts.push(Attempt {
            reply,
            agent: instance.adapter(),
            account_dir: config.account_dir(instance.adapter().name()),
            config,
            limit_only,
            model_warning,
        });
    }
    Ok(PlannedAttempts {
        attempts,
        quota_warnings,
        background,
        total,
        primary_quota,
        shell: primary_shell,
        above_reasons,
    })
}

/// Reapply the current policy to this call's own approvals. The runner cannot ask
/// for another decision, and a written reason alone cannot satisfy a new card.
pub(super) fn recheck_reply_policy(
    room: &Room,
    instance: &Instance,
    config: &Config,
    target: &ReplyTarget,
    task: &str,
    id: &str,
) -> Result<()> {
    let jobs = Jobs::new(room);
    let record = jobs.status(Some(&format!("id {id}")))?;
    let mut options = Options {
        access: jobs.declared_access(id),
        allow_unknown_model: target.allow_unknown_model,
        packet: target.packet,
        ..Options::default()
    };
    let name = instance.name();
    let account = instance.account_name();
    let cx = CallContext::load(room, Settings::load(room.path())?, name, task, &options)?;
    let general = cx
        .settings_file
        .as_ref()
        .map(|file| file.settings().clone())
        .unwrap_or_default();
    options.approvals = general.approvals.clone();
    let model = config.model.as_deref();
    let effort = config.effort.map(Effort::name);
    if let CallVerdict::Refuse { reason } = model_verdict(&general, account, model, effort) {
        anyhow::bail!(reason);
    }
    check_model_permissions(
        &general,
        account,
        model.filter(|_| target.explicit_model),
        effort.filter(|_| target.explicit_effort),
        record["model_reason"].as_str(),
    )?;
    let mut checked = config.clone();
    let (_, grant) = authorize_attempt(
        &cx,
        instance,
        0,
        &mut checked,
        &options,
        config.role.as_deref(),
        &mut None,
    )?
    .context("reply refused")?;
    let grant = grant.context("missing role grant for reply")?;
    let caps = timeout_above_role_limit(
        grant.role.name(),
        cx.roles.of(grant.role).max_time,
        target.explicit_timeout.then_some(config.timeout),
    );
    let modes = general.above_modes(name, account);
    if let Some(reason) = refused_above(name, modes, Some(&grant), caps.as_ref()) {
        anyhow::bail!(reason);
    }
    for (above, mode, card, kind, key) in [
        (
            grant.above.is_some(),
            modes.role,
            target.role_card,
            call_approval::Kind::Role,
            "role",
        ),
        (
            caps.is_some(),
            modes.caps,
            target.caps_card,
            call_approval::Kind::Caps,
            "caps",
        ),
    ] {
        if above && needs_card(mode, record["above_default_reasons"][key].as_str()) {
            ensure!(
                card,
                "{name}: {key} now needs approval; submit the reply again"
            );
            settled(&options, account, kind, None)?;
        }
    }
    if config.quota_approved {
        settled(&options, account, call_approval::Kind::QuotaAsk, None)?;
    }
    Ok(())
}

/// The refusal of a `continue` naming a job whose session is over `max_context`, unless the call
/// passed `fresh` (#375).
fn max_context_refusal(
    cx: &CallContext,
    options: &Options<'_>,
    adapter: &str,
    config: &Config,
) -> Option<String> {
    if options.fresh || !matches!(options.continuation, Some(Continue::Job(_))) {
        return None;
    }
    roomia_core::adapter::max_context_refusal(cx.room, &cx.jobs, adapter, config)
}

/// A call to an agent another room reserved for itself is refused with the reason (#178). The
/// owner room is never refused, and a stale pin (its owner room is gone) does not hold.
pub(super) fn reservation_refusal(cx: &CallContext, instance: &Instance) -> Result<()> {
    match roomia_core::pin::reserved_elsewhere(cx.room, instance.name()) {
        Some(reservation) => anyhow::bail!("{}", reservation.reason),
        None => Ok(()),
    }
}

/// The warnings a started or dry-run call reports.
pub(super) struct Notices {
    pub(super) background: bool,
    pub(super) warnings: Vec<String>,
    /// Those already printed, so they are not repeated at the end of the call.
    pub(super) displayed_warnings: Vec<String>,
}

/// Gather the call's warnings and decide whether it starts in the background.
#[allow(clippy::too_many_arguments)]
pub(super) fn collect_notices(
    cx: &CallContext,
    agents: &[Instance],
    attempts: &[Attempt],
    options: &Options<'_>,
    dry_run: bool,
    mut background: bool,
    total: Duration,
    mut quota_warnings: Vec<String>,
) -> Notices {
    let CallContext {
        room,
        task,
        ref settings,
        ref policy,
        ref roles,
        ref jobs,
        ..
    } = *cx;
    // The room's first job checkout gets a disk estimate, shown before the job starts.
    let mut checkout_notice = attempts
        .iter()
        .any(|attempt| uses_worktree(roles, policy, &attempt.config))
        .then(|| workspace::first_checkout_notice(room).ok().flatten())
        .flatten();
    let disk_warning = attempts
        .iter()
        .any(|attempt| uses_worktree(roles, policy, &attempt.config))
        .then(workspace::disk_warning)
        .flatten();
    let mut displayed_warnings = Vec::new();
    if options.mcp {
        background |= policy.max_block.is_some_and(|limit| total > limit);
        // A blocking call would only show the quota warning once the work is done; start it in
        // the background so the leader reads the warning first and can cancel the job.
        background |= !quota_warnings.is_empty() || checkout_notice.is_some();
    } else if !background && !dry_run {
        // The CLI prints the warning before a blocking call starts, not after it ends.
        for warning in quota_warnings.drain(..) {
            displayed_warnings.push(warning.clone());
            eprintln!("Warning: {warning}");
        }
        if let Some(notice) = checkout_notice.take() {
            eprintln!("Note: {notice}");
        }
    }
    let warnings = policy
        .account_failover
        .then_some(FAILOVER_WARNING.to_owned())
        .into_iter()
        .chain(
            attempts
                .iter()
                .filter_map(|attempt| attempt.estimate_warning(roles)),
        )
        .chain(
            (background || dry_run)
                .then(|| {
                    attempts.iter().enumerate().flat_map(|(index, attempt)| {
                        attempt
                            .model_warning
                            .as_deref()
                            .into_iter()
                            .flat_map(str::lines)
                            .map(move |warning| {
                                if index == 0 {
                                    warning.to_owned()
                                } else {
                                    format!("If used as a fallback, {warning}")
                                }
                            })
                    })
                })
                .into_iter()
                .flatten(),
        )
        .chain(quota_warnings)
        .chain(checkout_notice)
        .chain(disk_warning)
        .chain(
            attempts
                .first()
                .and_then(|attempt| token_cap_note(room, attempt, task)),
        )
        .chain(attempts.first().and_then(|attempt| {
            review_role_note(
                settings,
                roles,
                agents[0].name(),
                attempt.config.role.as_deref()?,
                task,
                options.kind.as_deref(),
                &options.paths,
            )
        }))
        .chain(
            attempts
                .first()
                .and_then(|attempt| output_path_note(room, attempt, task)),
        )
        .chain(
            attempts
                .first()
                .map(|attempt| {
                    let read_only = attempt.config.read_only
                        || attempt.config.role.as_deref().is_some_and(|role| {
                            roles
                                .capabilities(role)
                                .ok()
                                .is_some_and(|cap| cap.scope() == EditScope::ReadOnly)
                        });
                    crate::prompt_check::prompt_warnings(task, read_only)
                })
                .into_iter()
                .flatten(),
        )
        .chain(
            attempts
                .first()
                // A dry run that refuses the call does not also say it starts fresh.
                .filter(|attempt| {
                    max_context_refusal(cx, options, attempt.agent.name(), &attempt.config)
                        .is_none()
                })
                .and_then(|attempt| {
                    roomia_core::adapter::max_context_fresh_warning(
                        room,
                        jobs,
                        attempt.agent.name(),
                        &attempt.config,
                    )
                }),
        )
        .chain(options.extra_warnings.iter().cloned())
        .collect::<Vec<_>>();
    Notices {
        background,
        warnings,
        displayed_warnings,
    }
}

/// What the receipt says about the values the call took from the job it continues or starts from.
pub(super) fn kept_note(options: &Options<'_>, first: &Attempt) -> Option<String> {
    let kept = options.kept.as_ref()?;
    if first.config.model.as_deref() != Some(kept.model.as_str()) {
        return None;
    }
    let same_effort = options.effort.is_none() && first.config.effort == kept.effort;
    let values = if same_effort {
        "model and effort"
    } else {
        "model"
    };
    Some(format!("{values} taken from job {}", kept.id))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn load_general_settings(dir: &tempfile::TempDir, text: &str) -> Result<SettingsFile> {
        let path = dir.path().join("settings.json");
        fs::write(&path, text)?;
        SettingsFile::load(&path)
    }

    fn test_call_context<'a>(
        room: &'a Room,
        settings: Settings,
        settings_file: SettingsFile,
    ) -> Result<CallContext<'a>> {
        Ok(CallContext {
            room,
            task: "Check model permissions",
            settings,
            settings_file: Some(settings_file),
            policy: RoomPolicy::load(room.path())?,
            roles: roles::Policy::load(room)?,
            jobs: Jobs::new(room),
            reply_session: None,
            test_request: None,
            detached: false,
            strict: false,
            auto: false,
            level: Level::Two,
        })
    }
    #[test]
    fn model_permissions_refuse_blocked_model_and_blocked_effort() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = load_general_settings(
            &dir,
            r#"{
                "model_permissions": {
                    "accounts": {
                        "claude": {
                            "models": { "opus": "blocked", "sonnet": "direct" },
                            "efforts": { "max": "blocked" }
                        }
                    }
                }
            }"#,
        )?;
        let settings = file.settings();

        // A reason does not lift a block.
        for reason in [None, Some("Needs it.")] {
            let err = check_model_permissions(settings, "claude", Some("opus"), None, reason)
                .unwrap_err();
            assert_eq!(err.to_string(), "The model opus is blocked for claude.");

            let err =
                check_model_permissions(settings, "claude", Some("sonnet"), Some("max"), reason)
                    .unwrap_err();
            assert_eq!(err.to_string(), "The effort max is blocked for claude.");
        }
        Ok(())
    }

    #[test]
    fn model_permissions_take_direct_marks_or_a_reason() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = load_general_settings(
            &dir,
            r#"{
                "model_permissions": {
                    "accounts": {
                        "copilot": {
                            "models": { "fast": "direct", "small": "direct" },
                            "efforts": { "high": "direct" }
                        }
                    }
                }
            }"#,
        )?;
        let check = |model, effort, reason| {
            check_model_permissions(file.settings(), "copilot", model, effort, reason)
        };
        check(Some("fast"), Some("high"), None)?;
        check(None, Some("high"), None)?;
        // A call that names neither needs no reason.
        check(None, None, None)?;

        // A value with no mark needs a reason.
        for (model, effort, needs) in [
            (Some("plain"), None, "The model plain needs"),
            (Some("fast"), Some("medium"), "The effort medium needs"),
            (None, Some("medium"), "The effort medium needs"),
            (
                Some("plain"),
                Some("medium"),
                "The model plain and the effort medium need",
            ),
        ] {
            let err = check(model, effort, None).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "{needs} a written reason for copilot. Add `model_reason` with one or two lines explaining why this is needed.\nModels of copilot marked direct: fast, small."
                )
            );
            check(model, effort, Some("Needs depth."))?;
        }

        // Without a direct model the refusal has no list.
        let empty_dir = tempfile::tempdir()?;
        let empty = load_general_settings(&empty_dir, "{}")?;
        let err = check_model_permissions(empty.settings(), "copilot", Some("fast"), None, None)
            .unwrap_err();
        assert!(!err.to_string().contains("marked direct"), "{err}");
        Ok(())
    }

    #[test]
    fn plan_attempts_clears_blocked_default_effort_for_adapter_ignoring_effort() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path().join("room"))?;
        std::fs::write(
            room.path().join("routing.toml"),
            "[local]\neffort = \"high\"\n",
        )?;
        let settings = Settings::load(room.path())?;
        let instance = Instance::resolve(&room, &settings, "local")?;
        let settings_file = load_general_settings(
            &dir,
            r#"{
                "model_permissions": {
                    "accounts": {
                        "local": {
                            "models": { "llama": "direct" },
                            "efforts": { "high": "blocked" }
                        }
                    }
                }
            }"#,
        )?;
        let cx = test_call_context(&room, settings, settings_file)?;
        let options = Options {
            role: Some("viewer".into()),
            allow_unknown_model: true,
            ..Options::default()
        };
        let planned = plan_attempts(
            &cx,
            &[instance],
            &options,
            &Budgets::default(),
            roomia_core::view::Mode::ReadOnly,
            &mut None,
        )?;
        assert_eq!(planned.attempts.len(), 1);
        assert_eq!(planned.attempts[0].config.model.as_deref(), Some("llama"));
        assert_eq!(planned.attempts[0].config.effort, None);
        Ok(())
    }

    #[test]
    fn plan_attempts_dry_run_refuses_blocked_model_with_same_text() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path().join("room"))?;
        let settings = Settings::load(room.path())?;
        let instance = Instance::resolve(&room, &settings, "local")?;
        let settings_file = load_general_settings(
            &dir,
            r#"{
                "model_permissions": {
                    "accounts": {
                        "local": {
                            "models": { "blocked-model": "blocked" }
                        }
                    }
                }
            }"#,
        )?;
        let cx = test_call_context(&room, settings, settings_file)?;
        let options = Options {
            model: Some("blocked-model".into()),
            role: Some("viewer".into()),
            allow_unknown_model: true,
            ..Options::default()
        };
        let agents = [instance];
        let err = plan_attempts(
            &cx,
            &agents,
            &options,
            &Budgets::default(),
            roomia_core::view::Mode::ReadOnly,
            &mut None,
        )
        .err()
        .expect("blocked model should refuse");
        let refusal = format!("{err:#}");
        assert_eq!(refusal, "The model blocked-model is blocked for local.");

        let mut dry = Some(DryRun::default());
        let planned = plan_attempts(
            &cx,
            &agents,
            &options,
            &Budgets::default(),
            roomia_core::view::Mode::ReadOnly,
            &mut dry,
        )?;
        let preview = dry.unwrap().result(
            &planned.attempts,
            Vec::new(),
            None,
            planned.background,
            Vec::new(),
        );
        assert_eq!(preview["would_start"], false);
        assert_eq!(preview["refusals"], json!([refusal]));
        Ok(())
    }

    #[test]
    fn plan_attempts_asks_for_a_reason_and_never_for_a_card() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path().join("room"))?;
        let settings = Settings::load(room.path())?;
        let instance = Instance::resolve(&room, &settings, "codex")?;
        let settings_file = load_general_settings(
            &dir,
            r#"{
                "model_permissions": {
                    "accounts": {
                        "codex": {
                            "models": { "gpt-6-mini": "direct" },
                            "efforts": { "medium": "direct" }
                        }
                    }
                }
            }"#,
        )?;
        let cx = test_call_context(&room, settings, settings_file)?;
        let agents = [instance];
        let run_dry = |options: &Options<'_>| -> Result<Value> {
            let mut dry = Some(DryRun::default());
            let planned = plan_attempts(
                &cx,
                &agents,
                options,
                &Budgets::default(),
                roomia_core::view::Mode::ReadOnly,
                &mut dry,
            )?;
            Ok(dry.unwrap().result(
                &planned.attempts,
                Vec::new(),
                None,
                planned.background,
                Vec::new(),
            ))
        };

        // Direct marks need nothing; a value marked ask needs a reason.
        for (model, effort, asks) in [
            ("gpt-6-mini", None, false),
            ("gpt-6-mini", Some("medium"), false),
            ("gpt-6-mini", Some("low"), true),
            ("gpt-6-pro", None, true),
        ] {
            let options = |model_reason: Option<&str>| Options {
                model: Some(model.into()),
                effort: effort.map(str::to_owned),
                model_reason: model_reason.map(str::to_owned),
                role: Some("viewer".into()),
                allow_unknown_model: true,
                interactive: true,
                ..Options::default()
            };
            let bare = run_dry(&options(None))?;
            assert_eq!(
                bare["refusals"].to_string().contains("Add `model_reason`"),
                asks,
                "{bare}"
            );
            let reasoned = run_dry(&options(Some("Needs it.")))?;
            assert_eq!(reasoned["refusals"], json!([]), "{reasoned}");
            assert_eq!(reasoned["asks"], json!([]), "{reasoned}");
        }
        Ok(())
    }

    #[test]
    fn collect_notices_carries_extra_warnings() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path().join("room"))?;
        let settings = Settings::load(room.path())?;
        let instance = Instance::resolve(&room, &settings, "local")?;
        let settings_file = load_general_settings(&dir, "{}")?;
        let cx = test_call_context(&room, settings, settings_file)?;
        let agents = [instance];
        let options = Options {
            role: Some("viewer".into()),
            extra_warnings: vec!["this call spends the leader's own quota".into()],
            ..Options::default()
        };
        let planned = plan_attempts(
            &cx,
            &agents,
            &options,
            &Budgets::default(),
            roomia_core::view::Mode::ReadOnly,
            &mut None,
        )?;
        let notices = collect_notices(
            &cx,
            &agents,
            &planned.attempts,
            &options,
            true,
            planned.background,
            planned.total,
            planned.quota_warnings,
        );
        assert!(
            notices
                .warnings
                .iter()
                .any(|warning| warning == "this call spends the leader's own quota"),
            "{:?}",
            notices.warnings
        );
        Ok(())
    }
}
