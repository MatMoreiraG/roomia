use super::*;

/// A standing decision applies only to an attended call that passed the ordinary gates.
pub(super) fn settled(
    options: &Options<'_>,
    account: &str,
    kind: call_approval::Kind,
    dry: Option<&mut DryRun>,
) -> Result<bool> {
    match options.approvals.policy(account, kind) {
        None => Ok(false),
        Some(ApprovalTimeout::Allow) => Ok(true),
        Some(ApprovalTimeout::Deny) => {
            let error = anyhow::anyhow!(
                "The user's {} policy for {account} denies this call.",
                kind.name()
            );
            if let Some(dry) = dry {
                dry.refuse(&error);
                return Ok(true);
            }
            Err(error)
        }
    }
}

fn wait_for_approval(
    room: &Room,
    request: &call_approval::Request,
    options: &Options<'_>,
) -> Result<()> {
    let state = match options.approval_prompt {
        Some(prompt) => prompt(room, request)?,
        None => call_approval::wait(room.path(), request)?,
    };
    if let Some(refused) = call_approval::refusal(request, state, ApprovalTimeout::Deny) {
        if state == call_approval::State::Expired && request.kind != call_approval::Kind::Model {
            anyhow::bail!(
                "{refused} For a new request, the user can run \
                 `roomia --room {} approvals answer ID approve` (or `deny`) in another terminal \
                 while it is pending. To decide automatically, use \
                 `roomia approvals policy {} {} allow` or `deny`.",
                crate::shell_quote(&room.path().to_string_lossy()),
                crate::shell_quote(&request.account),
                request.kind.name()
            );
        }
        return Err(refused.into());
    }
    Ok(())
}

/// An ask mark always requires the user's answer for this choice. A written
/// explanation is shown on the card but cannot authorize the call.
pub(super) fn approve_model(
    cx: &CallContext,
    instance: &Instance,
    config: &Config,
    options: &Options<'_>,
    dry: Option<&mut DryRun>,
) -> Result<()> {
    let model = config.model.as_deref().unwrap_or("CLI default");
    let effort = config.effort.map(Effort::name).unwrap_or("CLI default");
    let detail = format!("model {model}, effort {effort} requires user approval");
    if !options.interactive {
        let error = anyhow::anyhow!("{detail}. An unattended call needs a direct mark.");
        if let Some(dry) = dry {
            dry.refuse(&error);
            return Ok(());
        }
        return Err(error);
    }
    if let Some(dry) = dry {
        dry.asks.push(detail);
        return Ok(());
    }
    let reason = written_reason(options);
    let request = call_approval::file(
        cx.room.path(),
        call_approval::New {
            kind: call_approval::Kind::Model,
            agent: instance.name(),
            account: instance.account_name(),
            detail,
            percent: None,
            role: None,
            reason: reason.as_deref(),
            task: cx.task,
        },
    )?;
    if !options.mcp {
        eprintln!("{}. {}", request.detail, answer_hint(cx.room, &request));
    }
    wait_for_approval(cx.room, &request, options)
}

/// The quota cap is checked before the ask level and stays a hard stop.
/// What [`approve_at_ask`] would do, for a dry run: the approval it would wait for, or the
/// refusal of an unattended call. Asks nothing.
pub(super) fn dry_ask(
    dry: &mut DryRun,
    instance: &Instance,
    quota: &Quota,
    forecast: QuotaForecast,
    now: DateTime<Utc>,
    options: &Options<'_>,
) -> Result<()> {
    let Ok(Some(ask)) = quota.check_gate(forecast, now) else {
        return Ok(());
    };
    if options.interactive {
        if settled(
            options,
            instance.account_name(),
            call_approval::Kind::QuotaAsk,
            Some(dry),
        )? {
            return Ok(());
        }
        dry.asks.push(format!(
            "{} is at its quota ask level ({}): the call would wait up to {} s for approval in \
             the Roomia app",
            instance.name(),
            ask.details,
            call_approval::WAIT.num_seconds()
        ));
    } else {
        dry.refuse(&anyhow::anyhow!(
            "{}",
            call_approval::unattended(instance.name(), &ask.details)
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn approve_at_ask(
    room: &Room,
    instance: &Instance,
    quota: &Quota,
    forecast: QuotaForecast,
    now: DateTime<Utc>,
    task: &str,
    options: &Options<'_>,
) -> Result<bool> {
    let Ok(Some(ask)) = quota.check_gate(forecast, now) else {
        return Ok(false);
    };
    ensure!(
        options.interactive,
        "{}",
        call_approval::unattended(instance.name(), &ask.details)
    );
    if settled(
        options,
        instance.account_name(),
        call_approval::Kind::QuotaAsk,
        None,
    )? {
        return Ok(true);
    }
    let request = call_approval::file(
        room.path(),
        call_approval::New {
            kind: call_approval::Kind::QuotaAsk,
            agent: instance.name(),
            account: instance.account_name(),
            detail: ask.details.clone(),
            percent: ask.percent,
            role: None,
            reason: None,
            task,
        },
    )?;
    if !options.mcp {
        eprintln!(
            "{} is at its quota ask level ({}). Waiting up to {} s for approval. {}",
            instance.name(),
            ask.details,
            call_approval::WAIT.num_seconds(),
            answer_hint(room, &request)
        );
    }
    wait_for_approval(room, &request, options)?;
    Ok(true)
}

/// Where the user answers a filed request, printed while its call waits. The command names the
/// room, because a room without jobs yet is not in the registry `roomia approvals` reads.
fn answer_hint(room: &Room, request: &call_approval::Request) -> String {
    format!(
        "The user answers in the Roomia app, or in another terminal with `roomia --room {} \
         approvals answer {id} approve` (or `deny`).",
        crate::shell_quote(&room.path().to_string_lossy()),
        id = request.id
    )
}

struct ReasonedCard<'a> {
    kind: call_approval::Kind,
    detail: String,
    role: Option<&'a str>,
    raw_reason: Option<&'a str>,
    missing_reason: String,
    unattended: String,
    dry_ask: String,
    waiting_note: String,
}

/// Asks the user about a call's reasoned override (`role_reason`, `caps_reason`,
/// `conversation_reason`): the card is filed and waited for, and a denial refuses the call.
#[allow(clippy::too_many_arguments)]
fn approve_reasoned_card(
    room: &Room,
    agent: &str,
    account: &str,
    task: &str,
    options: &Options<'_>,
    dry: Option<&mut DryRun>,
    card: ReasonedCard<'_>,
) -> Result<()> {
    let reason = card.raw_reason.and_then(clean_model_reason);
    if let Some(dry) = dry {
        if options.interactive && reason.is_none() {
            dry.refuse(&anyhow::anyhow!("{}", card.missing_reason));
        } else if options.interactive {
            if !settled(options, account, card.kind, Some(dry))? {
                dry.asks.push(card.dry_ask);
            }
        } else {
            dry.refuse(&anyhow::anyhow!("{}", card.unattended));
        }
        return Ok(());
    }
    if !options.interactive {
        anyhow::bail!("{}", card.unattended);
    }
    let Some(reason) = reason else {
        anyhow::bail!("{}", card.missing_reason);
    };
    if settled(options, account, card.kind, None)? {
        return Ok(());
    }
    let request = call_approval::file(
        room.path(),
        call_approval::New {
            kind: card.kind,
            agent,
            account,
            detail: card.detail,
            percent: None,
            role: card.role,
            reason: Some(&reason),
            task,
        },
    )?;
    if !options.mcp {
        eprintln!("{} {}", card.waiting_note, answer_hint(room, &request));
    }
    wait_for_approval(room, &request, options)
}

/// A role above the ceiling needs a reason and a decision.
#[allow(clippy::too_many_arguments)]
pub(super) fn approve_role(
    room: &Room,
    instance: &Instance,
    role: roles::Role,
    ceiling: roles::Role,
    task: &str,
    options: &Options<'_>,
    dry: Option<&mut DryRun>,
) -> Result<()> {
    let agent = instance.name();
    let detail = format!("above {agent}'s highest role, {ceiling}");
    let wait_secs = call_approval::WAIT.num_seconds();
    approve_reasoned_card(
        room,
        instance.name(),
        instance.account_name(),
        task,
        options,
        dry,
        ReasonedCard {
            kind: call_approval::Kind::Role,
            role: Some(role.name()),
            raw_reason: options.role_reason.as_deref(),
            missing_reason: format!(
                "{agent} asks for role {role}, above its highest role {ceiling}. Add a role_reason with one or two lines explaining why this role is needed."
            ),
            unattended: format!(
                "{agent}: role {role} is {detail}. Not started: approval is asked in the Roomia app only \
                 while a leader's call waits for it."
            ),
            dry_ask: format!(
                "{agent}: role {role} is {detail}; the call would wait up to {wait_secs} s for approval in the \
                 Roomia app"
            ),
            waiting_note: format!(
                "{agent} asks for role {role}, above its highest role {ceiling}. Waiting up to {wait_secs} s for \
                 approval."
            ),
            detail,
        },
    )
}

/// A longer timeout needs a reason and a decision.
pub(super) fn approve_caps(
    room: &Room,
    instance: &Instance,
    above: &CapsAbove,
    task: &str,
    options: &Options<'_>,
    dry: Option<&mut DryRun>,
) -> Result<()> {
    let agent = instance.name();
    let role = &above.role;
    let requested = above.requested_text();
    let limit = above.limit_text();
    let wait_secs = call_approval::WAIT.num_seconds();
    approve_reasoned_card(
        room,
        instance.name(),
        instance.account_name(),
        task,
        options,
        dry,
        ReasonedCard {
            kind: call_approval::Kind::Caps,
            detail: above.detail(),
            role: Some(role),
            raw_reason: options.caps_reason.as_deref(),
            missing_reason: format!(
                "{agent} asks for timeout {requested}, above the {role} role's default time limit {limit}. Add a caps_reason with one or two lines explaining why this time limit is needed."
            ),
            unattended: format!(
                "{agent}: timeout {requested} is above the {role} role's default time limit {limit}. Not started: approval \
                 is asked in the Roomia app only while a leader's call waits for it."
            ),
            dry_ask: format!(
                "{agent}: timeout {requested} is above the {role} role's default time limit {limit}; the call would \
                 wait up to {wait_secs} s for approval in the Roomia app"
            ),
            waiting_note: format!(
                "{agent} asks for timeout {requested}, above the {role} role's default time limit {limit}. Waiting up to \
                 {wait_secs} s for approval."
            ),
        },
    )
}

/// Refusal leaves the conversation open at its limit.
pub(super) fn approve_conversation_limit(
    room: &Room,
    limited: &jobs::LimitedConversation,
    task: &str,
    options: &Options<'_>,
) -> Result<()> {
    let agent = limited.agent.as_str();
    let limit = limited.conversation.limit;
    let turn = limited.conversation.round_trips + 1;
    let wait_secs = call_approval::WAIT.num_seconds();
    approve_reasoned_card(
        room,
        agent,
        &limited.account,
        task,
        options,
        None,
        ReasonedCard {
            kind: call_approval::Kind::ConversationLimit,
            detail: format!("turn {turn}, limit {limit} round trips"),
            role: None,
            raw_reason: options.conversation_reason.as_deref(),
            missing_reason: format!(
                "{agent} asks for turn {turn}, past its conversation limit of {limit} round trips. Add a conversation_reason with one or two lines explaining why another round trip is needed."
            ),
            unattended: format!(
                "{agent}: turn {turn} is past its conversation limit of {limit} round trips. Not started: approval \
                 is asked in the Roomia app only while a leader's call waits for it."
            ),
            dry_ask: format!(
                "{agent}: turn {turn} is past its conversation limit of {limit} round trips; the call would \
                 wait up to {wait_secs} s for approval in the Roomia app"
            ),
            waiting_note: format!(
                "{agent} asks for turn {turn}, past its conversation limit of {limit} round trips. Waiting up to \
                 {wait_secs} s for approval."
            ),
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timeout_above_the_role_limit_is_refused_without_a_reason_and_never_asks_unattended()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let _state = crate::temp_state();
        let room = Room::init(dir.path().join("room"))?;
        let settings = Settings::load(room.path())?;
        let instance = Instance::resolve(&room, &settings, "codex")?;
        let above = CapsAbove {
            role: "intern".into(),
            limit: Duration::from_secs(900),
            requested: Duration::from_secs(1200),
        };
        let missing = "codex asks for timeout 20m, above the intern role's default time limit 15m. Add a caps_reason with one or two lines explaining why this time limit is needed.";
        let options = |interactive: bool, reason: Option<&str>| Options {
            interactive,
            caps_reason: reason.map(str::to_owned),
            ..Options::default()
        };
        let reason = Some("The log file is large and takes longer to inspect.");
        let attended = options(true, None);
        let reasoned = options(true, reason);
        let unattended = options(false, reason);
        let approve = |options: &Options<'_>, dry: Option<&mut DryRun>| {
            approve_caps(
                &room,
                &instance,
                &above,
                "Inspect the state log",
                options,
                dry,
            )
        };

        // A real call without a reason is refused and no card is filed.
        let error = approve(&attended, None).unwrap_err();
        assert_eq!(error.to_string(), missing);
        // So is a call nobody waits on, reason or not.
        let error = approve(&unattended, None).unwrap_err();
        assert!(error.to_string().contains("Not started"), "{error}");
        assert!(call_approval::pending(room.path(), Utc::now()).is_empty());

        // A dry run lists the same refusals and, with a reason, the approval it would ask.
        let mut dry = DryRun::default();
        approve(&attended, Some(&mut dry))?;
        assert_eq!(dry.refusals, [missing]);
        let mut dry = DryRun::default();
        approve(&unattended, Some(&mut dry))?;
        assert!(
            dry.refusals[0].contains("Not started"),
            "{:?}",
            dry.refusals
        );
        let mut dry = DryRun::default();
        approve(&reasoned, Some(&mut dry))?;
        assert!(dry.refusals.is_empty(), "{:?}", dry.refusals);
        assert!(dry.asks[0].contains("up to 60 s"), "{:?}", dry.asks);
        assert!(call_approval::pending(room.path(), Utc::now()).is_empty());
        Ok(())
    }
}
