use super::*;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MiscTab {
    #[default]
    Budgets,
    Routing,
    /// The display names of the installed agents and registered accounts (names.json).
    Names,
    Trust,
    /// The home of every debug switch (saved in the theme file's `[debug]` table).
    Debug,
}

impl MiscTab {
    #[cfg(test)]
    pub const ALL: [Self; 5] = [
        Self::Budgets,
        Self::Routing,
        Self::Names,
        Self::Trust,
        Self::Debug,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Budgets => "Budgets",
            Self::Routing => "Routing",
            Self::Names => "Display names",
            Self::Trust => "Trust",
            Self::Debug => "Debug",
        }
    }

    pub(super) fn path(self, room: Option<&Path>) -> anyhow::Result<Option<PathBuf>> {
        Ok(match self {
            Self::Budgets => Some(
                quota::config_root()
                    .context("HOME or XDG_CONFIG_HOME is required")?
                    .join("budgets.toml"),
            ),
            Self::Routing => room
                .map(|room| room.join("routing.toml"))
                .or_else(settings::path),
            Self::Names => {
                Some(roomia_core::names::path().context("HOME or XDG_CONFIG_HOME is required")?)
            }
            Self::Trust => Some(trust::path()?),
            // The theme file's path is the app's choice (`--theme`): `MiscSource::theme`.
            Self::Debug => None,
        })
    }
}

pub(super) fn routing_fields(adapter: &str) -> impl Iterator<Item = Row> + '_ {
    ROUTING_FIELDS
        .iter()
        .copied()
        .filter(move |field| match field.key {
            // The marks of each model and effort decide, so there is no default effort row (#373).
            // routing.toml's key still loads.
            "effort" => false,
            "plan" | "monthly_cap" | "pace_credits" | "overage" => adapter == "copilot",
            "backend" | "url" | "power" => adapter == "local",
            "limits.five_hour" => Period::FiveHour.supported(adapter),
            "limits.weekly" => Period::Weekly.supported(adapter),
            _ => true,
        })
}

/// The window and side (`true` for the ask threshold) a `<period>_cap` or `<period>_ask` key
/// names.
pub fn budget_field(key: &str) -> Option<(Period, bool)> {
    let (period, suffix) = key.rsplit_once('_')?;
    let period = Period::parse(period).ok()?;
    match suffix {
        "ask" => Some((period, true)),
        "cap" => Some((period, false)),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MiscSource {
    pub tab: MiscTab,
    pub room: Option<PathBuf>,
    /// The theme file the app reads, for the Debug tab.
    pub theme: Option<PathBuf>,
}

pub struct MiscRead {
    pub path: Option<PathBuf>,
    pub data: Result<MiscData, String>,
    pub(super) watches: Vec<FileWatch>,
    pub(super) read_at: Instant,
}

impl MiscRead {
    pub fn changed(&self, tab: MiscTab) -> bool {
        // Active temporary overrides can expire without an edit to the room file.
        (tab == MiscTab::Budgets && self.read_at.elapsed() >= Duration::from_secs(30))
            || self
                .watches
                .iter()
                .cloned()
                .any(|mut watch| watch.changed())
    }
}

pub enum MiscData {
    Editable(MiscEditable),
    /// Trusted workspace paths recorded in `trusted.json`.
    Trusted(Vec<PathBuf>),
}

/// Removes `path` from the trusted folders list. Only removes trust; never grants it.
pub fn remove_trusted_folder(path: &Path) -> anyhow::Result<PathBuf> {
    trust::remove(path)
}

pub struct MiscEditable {
    pub groups: Vec<MiscGroup>,
    /// Keys in the budget files that the reader ignores (Budgets page only), read-only.
    pub notices: Vec<String>,
    pub(super) file: MiscFile,
}

pub(super) enum MiscFile {
    Budgets(Box<BudgetsFile>),
    Debug(Box<settings::TomlFile>),
    Names,
    Routing {
        room: Option<(PathBuf, Seen)>,
        settings_file: Option<Box<settings::SettingsFile>>,
    },
}

/// The pin mark one Routing agent group shows (#178): this room pinned the agent, or another
/// room reserved it.
#[derive(Clone, Debug, PartialEq)]
pub enum PinMark {
    Pinned,
    Reserved(Reservation),
}

pub struct MiscGroup {
    pub name: String,
    pub note: Option<String>,
    pub rows: Vec<MiscRow>,
    /// The Budgets page's window rows of this account, in place of `rows`.
    pub windows: Vec<BudgetRow>,
    /// The Routing page's pin mark for this agent, when it has one.
    pub pin_mark: Option<PinMark>,
}

/// Compact one-line overview of an agent's routing settings, readable without expanding the card.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoutingSummary {
    pub enabled: Option<bool>,
    pub role: Option<String>,
    pub sandbox: Option<String>,
    pub details: Vec<String>,
    pub custom_count: usize,
}

impl RoutingSummary {
    pub fn from_group(group: &MiscGroup, advanced: bool) -> Self {
        let mut enabled = None;
        let mut role = None;
        let mut sandbox = None;
        let mut details = Vec::new();
        let mut custom_count = 0usize;

        if !advanced && roomia_core::agent_limits::sandbox_lock(&group.name).is_some() {
            sandbox = Some("required".to_owned());
        }

        for row in &group.rows {
            if row.field.advanced != advanced {
                continue;
            }
            if row.marker.is_some() {
                custom_count += 1;
            }
            let value = row.value.trim();
            if !advanced {
                match row.field.key {
                    "enabled" => enabled = Some(value == "true"),
                    "role" => {
                        role = row
                            .role
                            .as_ref()
                            .map(|menu| menu.shown_label())
                            .or_else(|| (!value.is_empty()).then(|| value.to_owned()));
                    }
                    "sandbox" => {
                        if sandbox.is_none() {
                            let shown = if value.is_empty() {
                                row.field.default
                            } else {
                                value
                            };
                            if !shown.is_empty() {
                                sandbox = Some(shown.to_owned());
                            }
                        }
                    }
                    "routes" if !value.is_empty() => details.push(format!("routes: {value}")),
                    "chairs" if !value.is_empty() => details.push(format!("chairs: {value}")),
                    "mode" if !value.is_empty() => details.push(format!("mode: {value}")),
                    "workspace" if !value.is_empty() => details.push(format!("lock: {value}")),
                    "timeout" if !value.is_empty() => details.push(format!("timeout: {value}")),
                    "hard_timeout" if !value.is_empty() => details.push(format!("hard: {value}")),
                    "plan" if !value.is_empty() => details.push(format!("plan: {value}")),
                    "backend" if !value.is_empty() => details.push(format!("backend: {value}")),
                    "above_default.role" if !value.is_empty() && value != "ask" => {
                        details.push(format!("above role: {value}"));
                    }
                    "above_default.caps" if !value.is_empty() && value != "ask" => {
                        details.push(format!("above time: {value}"));
                    }
                    _ => {}
                }
            } else {
                match row.field.key {
                    "weight" if !value.is_empty() => details.push(format!("weight: {value}")),
                    "chairs_total" if !value.is_empty() => {
                        details.push(format!("all-room chairs: {value}"));
                    }
                    "limits.five_hour" if !value.is_empty() => {
                        details.push(format!("5 h cap: {value}"));
                    }
                    "limits.weekly" if !value.is_empty() => {
                        details.push(format!("weekly cap: {value}"));
                    }
                    "models" if !value.is_empty() => {
                        details.push(format!("models: {}", model_list_summary(value)));
                    }
                    "conversation" if value == "true" => details.push("conversation".to_owned()),
                    "allow_connected_apps" if value == "true" => {
                        details.push("connected apps".to_owned());
                    }
                    "approval" if !value.is_empty() && value != "ask" => {
                        details.push(format!("{}: {value}", row.field.label));
                    }
                    _ => {}
                }
            }
        }

        Self {
            enabled,
            role,
            sandbox,
            details,
            custom_count,
        }
    }
}

/// The most models an agent's routing summary names before it counts the rest.
const SUMMARY_MODELS: usize = 3;

/// A saved `models` value for the routing summary: a long list keeps its first names, so the
/// line and its tooltip stay short.
pub(super) fn model_list_summary(value: &str) -> String {
    match serde_json::from_str::<Vec<String>>(value) {
        Ok(models) if models.len() > SUMMARY_MODELS => format!(
            "{}, {}",
            models[..SUMMARY_MODELS].join(", "),
            words::more_models(models.len() - SUMMARY_MODELS)
        ),
        _ => value.to_owned(),
    }
}

pub struct MiscRow {
    pub field: Row,
    pub key: String,
    pub value: String,
    pub marker: Option<&'static str>,
    pub note: Option<String>,
    pub editable: bool,
    /// Its key is in the file, so Reset can remove it.
    pub resettable: bool,
    /// On an agent's `role` row: its "Highest role without approval" dropdown and restrictions.
    pub role: Option<RoleMenu>,
}

impl MiscRow {
    /// A row of a page with no advanced settings.
    pub(super) fn plain(field: Row, key: String, value: String, editable: bool) -> Self {
        Self {
            field,
            key,
            value,
            marker: None,
            note: None,
            editable,
            resettable: false,
            role: None,
        }
    }
}
