use super::*;

/// The theme chooser's first entry: the empty value means the default theme file. The view adds
/// the theme files it found after it.
pub const DEFAULT_THEME_LABEL: &str = "Default (theme.toml)";

/// The closed set a List row's values come from, when there is one; `None` leaves the row an
/// ordered list of free entries.
fn list_choices(key: &str) -> Option<&'static [&'static str]> {
    // `routing.AGENT.roles`: the role names; aliases a file may still hold stay as extra rows.
    (key == "roles" || key.ends_with(".roles")).then_some(&["intern", "junior", "senior"])
}

/// The choices a row's typed control lists. `ThemeFile` gets only the default entry here; the
/// view appends the theme files it found.
pub fn row_choices(row: &Row) -> Vec<Choice> {
    match row.kind {
        RowKind::Choice(words) => words
            .iter()
            .map(|word| Choice::new(word, word, true))
            .collect(),
        RowKind::ThemeFile => vec![Choice::new("", words::default_theme_label(), true)],
        RowKind::List => list_choices(row.key).map_or_else(Vec::new, |words| {
            words
                .iter()
                .map(|word| Choice::new(word, word, true))
                .collect()
        }),
        _ => Vec::new(),
    }
}

/// The choices of the Room page's leader view row, whose unset value follows the app setting.
pub fn room_leader_view_choices() -> Vec<Choice> {
    std::iter::once(Choice::new("", words::app_setting(), true))
        .chain(["terminal", "chat"].map(|word| Choice::new(word, word, true)))
        .collect()
}

/// What roomia already knows, offered by the choosers of text settings.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Known {
    /// `(id, shown name)` of the installed agents, the registered accounts and the agents the
    /// room's routing.toml names.
    pub agents: Vec<(String, String)>,
    /// `(id, shown name)` of the accounts `roomia lead` can start.
    pub leaders: Vec<(String, String)>,
    pub profiles: Vec<String>,
    /// `(id, label)` of each agent's models, from the cached catalogs.
    pub models: BTreeMap<String, Vec<(String, String)>>,
    /// `(folder, name)` of the rooms in the main window's list; [`Known::read`] leaves it empty.
    pub rooms: Vec<(String, String)>,
}

impl Known {
    /// Reads files and caches, without running a CLI. Blocking; run off the UI thread.
    pub fn read(room: Option<&Path>, settings: &Settings) -> Self {
        let names = Names::load();
        let named = |id: String| {
            let shown = names.show(&id).to_owned();
            (id, shown)
        };
        let installed = installed_agents();
        let registered: Vec<(String, String)> = accounts::all()
            .into_iter()
            .map(|account| (account.name, account.service))
            .collect();
        let builtin = route::Settings::default();
        let routing = room
            .and_then(|room| route::Settings::load(room).ok())
            .unwrap_or_default();
        let mut agents: Vec<String> = installed.clone();
        agents.extend(registered.iter().map(|(name, _)| name.clone()));
        agents.extend(
            routing
                .agents()
                .filter(|agent| builtin.agents().all(|known| known != *agent))
                .map(str::to_owned),
        );
        let mut seen = BTreeSet::new();
        agents.retain(|agent| seen.insert(agent.clone()));
        let leaders = app_leader::lead_choices(&Leader::None, &installed, &registered)
            .into_iter()
            .map(|choice| named(choice.account))
            .collect();
        let models = settings_models::cached_catalogs(room, settings)
            .into_iter()
            .map(|(account, catalog)| {
                let models = catalog
                    .models
                    .into_iter()
                    .map(|model| (model.id, model.label))
                    .collect();
                (account, models)
            })
            .collect();
        Self {
            agents: agents.into_iter().map(named).collect(),
            leaders,
            profiles: profile::states()
                .unwrap_or_default()
                .into_iter()
                .filter(|state| state.valid)
                .map(|state| state.name)
                .collect(),
            models,
            rooms: Vec::new(),
        }
    }
}

/// Whether a text setting has a chooser filled from what roomia knows ([`chooser`]).
pub fn is_chooser(key: &str) -> bool {
    chooser(&Known::default(), key, "", "").is_some()
}

/// The row that names the agent whose models a model chooser lists.
pub fn model_agent_key(key: &str) -> Option<&'static str> {
    match key {
        "merge.auto_review_model" => Some("merge.auto_review_agent"),
        "vault.wiki_model" => Some("vault.wiki_agent"),
        "vault.garden_model" => Some("vault.garden_agent"),
        _ => None,
    }
}

/// The choices of a chooser row. Where the setting can be unset, the first one is the empty value,
/// named after what it falls back to. `agent` is the value of [`model_agent_key`]'s row;
/// `app_leader` is General's default leader account, for the Room page's leader row.
pub fn chooser(known: &Known, key: &str, agent: &str, app_leader: &str) -> Option<Vec<Choice>> {
    let choice = |value: &str, label: &str| Choice::new(value, label, true);
    let after = |unset: &str, listed: &[(String, String)]| {
        std::iter::once(choice("", unset))
            .chain(listed.iter().map(|(value, label)| choice(value, label)))
            .collect()
    };
    let models = || known.models.get(agent).map_or(&[][..], Vec::as_slice);
    Some(match key {
        "startup.room" => [
            choice("none", words::no_room_at_start()),
            choice("last", words::last_room_at_start()),
        ]
        .into_iter()
        .chain(known.rooms.iter().map(|(path, name)| choice(path, name)))
        .collect(),
        "profile.default" => known
            .profiles
            .iter()
            .map(|name| choice(name, name))
            .collect(),
        "posture.leader" if app_leader.is_empty() => {
            after(words::default_automatic_leader(), &known.leaders)
        }
        "posture.leader" => after(&words::default_app_leader(app_leader), &known.leaders),
        "merge.resolver_agent" => after(words::no_resolver_agent(), &known.agents),
        "merge.auto_review_agent" => after(words::default_review_agent(), &known.agents),
        "merge.auto_review_model" => after(words::default_review_model(), models()),
        "vault.wiki_agent" => after(words::default_wiki_agent(), &known.agents),
        "vault.garden_agent" => after(words::default_note_agent(), &known.agents),
        "vault.wiki_model" | "vault.garden_model" => after(words::default_agent_model(), models()),
        _ => return None,
    })
}

/// `choices` for a row holding `value`: an unset row with no entry for it gets one naming its
/// default, so it never reads as an empty Other.
pub fn with_unset(row: &Row, value: &str, mut choices: Vec<Choice>) -> Vec<Choice> {
    if value.is_empty() && !choices.iter().any(|choice| choice.value.is_empty()) {
        let label = if row.default.is_empty() {
            words::unset().to_owned()
        } else {
            words::default_value(row.default)
        };
        choices.insert(0, Choice::new("", &label, true));
    }
    choices
}

/// A List row's text as items: comma-separated, trimmed, empties dropped.
pub fn list_items(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The unit a Whole row's number is stored in, when it is a size or a duration the number field
/// can show. Rows with no unit (counts) and units it does not know keep the text field.
fn number_unit(row: &Row) -> Option<Unit> {
    // The one size whose unit lives in the help text, not `Row::unit`.
    if row.key == "custom.build.scratch_ram_mb" {
        return Some(Unit::Megabytes);
    }
    match row.unit {
        "s" => Some(Unit::Seconds),
        "min" => Some(Unit::Minutes),
        "ms" => Some(Unit::Milliseconds),
        "%" => Some(Unit::Percent),
        "KiB" => Some(Unit::KibiBytes),
        "bytes" => Some(Unit::Bytes),
        _ => None,
    }
}

/// The bounds a Whole row's number field enforces, from its settings field when there is one.
fn number_bounds(row: &Row) -> (u64, u64) {
    match settings::field(row.key).map(|field| field.kind) {
        Some(Kind::Number { min, max, .. }) => (min, max),
        _ => (0, u64::MAX),
    }
}

/// The typed control for `row`: `pick_control_free` over the row's value kind and choices, with
/// the number field's bounds and unit filled in. `Control::Text` keeps the plain text field —
/// free text, decimals, and numbers that are no size or duration.
pub fn row_control(row: &Row) -> Control {
    let (kind, choices) = match row.kind {
        RowKind::Toggle => (ValueKind::Bool, Vec::new()),
        RowKind::Choice(_) | RowKind::ThemeFile => (ValueKind::Text, row_choices(row)),
        RowKind::List => (ValueKind::TextList, row_choices(row)),
        RowKind::Whole => {
            let Some(unit) = number_unit(row) else {
                return Control::Text;
            };
            let (min, max) = number_bounds(row);
            return match pick_control_free(ValueKind::Number, &[], false) {
                Control::Number { .. } => Control::Number {
                    min,
                    max,
                    unit: Some(unit),
                },
                other => other,
            };
        }
        RowKind::Decimal | RowKind::Text => return Control::Text,
    };
    pick_control_free(kind, &choices, true)
}

/// The NumberState for a number-control row whose saved `value` is a whole number; `None` keeps
/// the row's text field (a count, "none", or empty).
pub fn number_state(row: &Row, value: &str) -> Option<NumberState> {
    let Control::Number {
        min,
        max,
        unit: Some(unit),
    } = row_control(row)
    else {
        return None;
    };
    let stored = value.trim().parse().ok()?;
    Some(NumberState::new(stored, unit, min, max))
}
