use super::*;

/// What a call does about the menu of models.
pub(super) enum MenuStep {
    /// Start nothing and return this menu.
    Reply(Value),
    /// Run the call as it is.
    Run,
    /// Run the call with this row of a menu for this kind of task.
    Start(menu::Kind, menu::Row),
}

/// Whether the call gets a menu, picks from one, or runs. Only a leader's call that names no
/// model gets one; a call that names a job to continue or start from keeps that job's model.
pub(super) fn menu_step(
    cx: &CallContext,
    name: &str,
    options: &mut Options<'_>,
) -> Result<MenuStep> {
    let Some(ask) = &options.leader else {
        return Ok(MenuStep::Run);
    };
    let picks = ask.menu.is_some() || ask.pick.is_some();
    if options.model.is_some() {
        ensure!(
            !picks,
            "pass menu and pick, or name the model and effort, not both"
        );
        return Ok(MenuStep::Run);
    }
    if options.from_saved.is_some() || matches!(options.continuation, Some(Continue::Job(_))) {
        ensure!(
            !picks,
            "a call that continues a job or starts from its saved work keeps its model; drop \
             menu and pick, or name model and effort"
        );
        return Ok(MenuStep::Run);
    }
    ensure!(
        ask.pick.is_none() || options.effort.is_none(),
        "a picked row has its own effort; drop effort, or name model and effort"
    );
    let scope = menu_scope(cx, options);
    let step = menu::with_menus(|menus| menu::step(ask, &scope, name, menus, Utc::now()))?;
    let why = match step {
        menu::Step::Start {
            kind,
            row,
            estimate,
        } => {
            options.estimate = estimate;
            return Ok(MenuStep::Start(kind, row));
        }
        menu::Step::Page { id, menu } => {
            let page = ask.page.unwrap_or(1);
            return Ok(MenuStep::Reply(menu.reply(&id, page, None, options.mcp)));
        }
        menu::Step::New { why } => why,
    };
    Ok(match new_menu(cx, name, options, ask.kind(cx.task))? {
        Some(menu) => MenuStep::Reply(show_menu(menu, options, why.as_deref())),
        None => {
            ensure!(
                ask.pick.is_none(),
                "{name} takes no model; drop menu and pick"
            );
            MenuStep::Run
        }
    })
}

fn menu_scope(cx: &CallContext, options: &Options<'_>) -> menu::Scope {
    menu::Scope {
        task: cx.task.trim().to_owned(),
        role: options.role.clone(),
        access: options.access.clone(),
        estimate: options.estimate,
    }
}

/// Refresh stale account readings once per login. Provider-specific meters are
/// read separately by quota_for_call when the model is known.
pub(super) fn refresh_call_quotas(room: &Room, settings: &Settings, instances: &[Instance]) {
    let workspace = room.workspace();
    if let Err(error) = refresh_quotas(room.path(), &workspace, settings, instances) {
        eprintln!("warning: quota refresh failed: {error:#}");
    }
    for line in refresh_accounts(room.path(), &workspace, settings, instances, false, false) {
        if line.contains("not refreshed:") {
            eprintln!("warning: {line}");
        }
    }
}

/// Build the menu for the named agent, or for every one that could take an auto call. `None`
/// only for an explicit call to an agent that takes no model.
pub(super) fn new_menu(
    cx: &CallContext,
    name: &str,
    options: &Options<'_>,
    kind: menu::Kind,
) -> Result<Option<menu::Menu>> {
    let CallContext {
        room,
        ref settings,
        ref roles,
        ..
    } = *cx;
    let takes_model = |instance: &Instance| instance.adapter() != Agent::Local;
    let instances = if cx.auto {
        instances::all(room, settings)?
            .into_iter()
            .filter(|instance| {
                instance.installed(room)
                    && roomia_core::pin::reserved_elsewhere(room, instance.name()).is_none()
            })
            .collect()
    } else {
        let instance = Instance::resolve(room, settings, name)?;
        if takes_model(&instance) {
            reservation_refusal(cx, &instance)?;
            let checks = crate::preflight::checks(room, &instance, None, false);
            if let Some(check) = checks.iter().find(|check| check.refuses()) {
                anyhow::bail!("{}; no job was started", check.detail);
            }
        }
        vec![instance]
    };
    let (instances, fixed): (Vec<_>, Vec<_>) = instances.into_iter().partition(takes_model);
    if instances.is_empty() && !cx.auto {
        return Ok(None);
    }
    let mode = if options.dry_run {
        roomia_core::view::Mode::ReadOnly
    } else {
        refresh_call_quotas(room, settings, &instances);
        roomia_core::view::Mode::Refresh
    };
    let accounts: Vec<(Instance, Effort)> = instances
        .into_iter()
        .map(|instance| {
            let (agent, adapter) = (instance.name(), instance.adapter().name());
            let (_, role) = shell_role(settings, roles, options, agent, adapter);
            let max_effort = settings
                .authorize_role(roles, agent, adapter, role)
                .map_or(Effort::Max, |grant| roles.of(grant.role).max_effort);
            (instance, max_effort)
        })
        .collect();
    let fallback = GeneralSettings::default();
    let source = menu::Source {
        room,
        routing: settings,
        settings: cx
            .settings_file
            .as_ref()
            .map_or(&fallback, |file| file.settings()),
        file: cx.settings_file.as_ref(),
        allow_unknown_model: options.allow_unknown_model,
        mode,
        strict: cx.strict,
        estimate: options.estimate,
    };
    let no_model = fixed
        .iter()
        .map(|instance| instance.name().to_owned())
        .collect();
    let inputs = menu::gather(&source, &accounts, no_model);
    let scope = menu_scope(cx, options);
    Ok(Some(menu::build(scope, kind, &inputs, Utc::now())))
}

/// Keep a new menu for a later pick and return the page the call asks for.
pub(super) fn show_menu(menu: menu::Menu, options: &Options<'_>, why: Option<&str>) -> Value {
    let page = options.leader.as_ref().and_then(|ask| ask.page);
    let id = menu::with_menus(|menus| menus.keep(menu.clone(), Utc::now()));
    menu.reply(&id, page.unwrap_or(1), why, options.mcp)
}
