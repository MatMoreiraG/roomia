use super::*;

/// What `call` loads once; every later step only reads it.
pub(super) struct CallContext<'a> {
    pub(super) room: &'a Room,
    pub(super) task: &'a str,
    pub(super) settings: Settings,
    /// One settings.json snapshot for defaults, permissions and subscription plans.
    pub(super) settings_file: Option<SettingsFile>,
    pub(super) policy: RoomPolicy,
    pub(super) roles: roles::Policy,
    pub(super) jobs: Jobs,
    /// The session selected with the job ID before any approval wait.
    pub(super) reply_session: Option<String>,
    /// The line of the task that asks to run tests, when the room's `[check]` is on.
    pub(super) test_request: Option<String>,
    pub(super) detached: bool,
    pub(super) strict: bool,
    pub(super) auto: bool,
    pub(super) tier: Tier,
}

impl<'a> CallContext<'a> {
    pub(super) fn load(
        room: &'a Room,
        mut settings: Settings,
        name: &str,
        task: &'a str,
        options: &Options<'_>,
    ) -> Result<Self> {
        let policy = RoomPolicy::load(room.path())?;
        // A packet holds source, where "run the tests" is a line to explain, not a request.
        let test_request = (policy.check.enabled && !options.packet)
            .then(|| asks_to_run_tests(task))
            .flatten();
        let roles = roles::Policy::load(room)?;
        // An untrusted folder cannot turn conversations on from its own routing table (#249).
        if !roles.trusted {
            settings.ignore_conversation_keys();
        }
        let jobs = Jobs::new(room);
        // C11: with `[calls] runner = "detached"` every call takes the one door (`submit`), and every
        // origin gets the quota check MCP has (`strict`).
        let detached = policy.runner()? == Runner::Detached;
        let strict = options.mcp || detached;
        let auto = name == "auto" && !matches!(options.continuation, Some(Continue::Job(_)));
        let tier = options.tier.unwrap_or_else(|| infer_tier(task));
        Ok(Self {
            room,
            task,
            settings,
            settings_file: SettingsFile::load_default().ok(),
            policy,
            roles,
            jobs,
            reply_session: None,
            test_request,
            detached,
            strict,
            auto,
            tier,
        })
    }
}

/// The agents to try, the primary first: the continued session's, the routed ones or the named one.
pub(super) fn choose_agents(
    cx: &mut CallContext,
    name: &str,
    options: &mut Options,
) -> Result<Vec<Instance>> {
    let CallContext {
        room,
        task,
        ref settings,
        ref jobs,
        auto,
        tier,
        ..
    } = *cx;
    let agents = if let Some(Continue::Job(id)) = &mut options.continuation {
        let job = jobs.session_job_with_costs(
            id,
            (name != "auto").then_some(name),
            &room.cost_history()?,
        )?;
        let instance = Instance::resolve(room, settings, &job.agent)?;
        let mut identity = Config::default();
        instance.configure(&mut identity);
        ensure!(
            identity.matches_account(instance.adapter().name(), &job),
            "{} belongs to a different account",
            job.label
        );
        cx.reply_session = Some(job.session);
        *id = job.id;
        vec![instance]
    } else if auto {
        let decision = route_task(
            room,
            task,
            options
                .tier
                .or_else(|| options.kind.is_none().then_some(tier)),
            options.kind.as_deref(),
            settings,
        )?;
        // Auto skips an agent another room reserved (#178); when every candidate is reserved the
        // call is refused with the first reason, the same words an explicit call gets.
        let mut reserved = None;
        let agents = decision
            .ranked
            .into_iter()
            .map(|candidate| Instance::resolve(room, settings, &candidate.agent))
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .filter(
                |instance| match roomia_core::pin::reserved_elsewhere(room, instance.name()) {
                    Some(reservation) => {
                        let _ = reserved.get_or_insert(reservation);
                        false
                    }
                    None => true,
                },
            )
            .collect::<Vec<_>>();
        if agents.is_empty()
            && let Some(reservation) = reserved
        {
            anyhow::bail!("{}", reservation.reason);
        }
        agents
    } else {
        vec![Instance::resolve(room, settings, name)?]
    };
    anyhow::ensure!(
        !agents.is_empty(),
        "{}",
        roomia_core::route::NO_AGENTS_INSTALLED
    );
    Ok(agents)
}

/// Check the leader read each called agent's current card. Returns the card text of an agent
/// with no recorded read, for this call's result; refuses once with the new text when a card
/// changed.
pub(super) fn check_card_reads(
    cx: &CallContext,
    agents: &[Instance],
    options: &Options<'_>,
) -> Result<Option<String>> {
    let CallContext {
        room,
        ref policy,
        auto,
        ..
    } = *cx;
    let mut shown = Vec::new();
    if let Some(session) = options
        .leader_session
        .as_deref()
        .filter(|_| !options.dry_run)
    {
        // An auto call is checked against the agent routing ranks first.
        for agent in agents.iter().take(if auto { 1 } else { agents.len() }) {
            let card = manual::current_card(room, agent);
            let hash = roomia_core::card_reads::hash_card(&card);
            if let Some(text) = roomia_core::card_reads::check(
                room.path(),
                session,
                agent.name(),
                &hash,
                &card,
                policy.leader.card_read_minutes,
                chrono::Utc::now(),
            )? {
                shown.push(text);
            }
        }
    }
    Ok((!shown.is_empty()).then(|| shown.join("\n\n")))
}

/// Turn the `from_saved` selector into the ID of the job whose saved work the checkout starts from.
pub(super) fn resolve_from_saved(
    cx: &CallContext,
    options: &mut Options,
    dry: &mut Option<DryRun>,
) -> Result<()> {
    let CallContext { room, ref jobs, .. } = *cx;
    // `from_saved` (C13) is refused here, before any approval card, job or spend, when the job
    // has no saved work or its branch is gone. There is no fallback to a clean checkout.
    if let Some(selector) = options.from_saved.clone() {
        let start = jobs.saved_start(room, &selector).and_then(|saved| {
            ensure!(
                options.worktree != Some(false),
                "from_saved needs a job checkout; drop worktree: false (the saved work of job {} \
                 stays on its branch)",
                saved.job
            );
            Ok(saved)
        });
        match (start, dry.as_mut()) {
            (Ok(saved), _) => options.from_saved = Some(saved.job),
            (Err(error), Some(dry)) => dry.refuse(&error),
            (Err(error), None) => return Err(error),
        }
    }
    Ok(())
}

/// A call that continues a job, or starts from its saved work, takes that job's declared file
/// access when it declares none of its own (#227). A read-only call takes the paths as reads.
pub(super) fn inherit_access(cx: &CallContext, options: &mut Options) {
    if options.access.is_some() {
        return;
    }
    let continued = match &options.continuation {
        Some(Continue::Job(id)) => Some(id),
        _ => None,
    };
    let read_only =
        options.read_only || options.conversation || options.kind.as_deref() == Some("review");
    options.access = continued
        .into_iter()
        .chain(&options.from_saved)
        .find_map(|id| cx.jobs.declared_access(id))
        .map(|access| {
            if read_only {
                access.into_read_only()
            } else {
                access
            }
        });
}

/// A leader's call that names no model and continues a job, or starts from its saved work, runs
/// on that job's model and effort. [`kept_model`] leaves out an agent of another service.
pub(super) fn inherit_model(cx: &CallContext, options: &mut Options) {
    if options.leader.is_none() || options.model.is_some() {
        return;
    }
    let continued = match &options.continuation {
        Some(Continue::Job(id)) => Some(id),
        _ => None,
    };
    options.kept = continued
        .into_iter()
        .chain(&options.from_saved)
        .find_map(|id| cx.jobs.model_of(id));
}

/// The earlier job whose model `instance` takes: only an agent of the same service can.
pub(super) fn kept_model<'a>(
    cx: &CallContext,
    options: &'a Options<'_>,
    instance: &Instance,
) -> Option<&'a jobs::JobModel> {
    let kept = options.kept.as_ref()?;
    let ran = Instance::resolve(cx.room, &cx.settings, &kept.agent).ok()?;
    (ran.adapter() == instance.adapter()).then_some(kept)
}
