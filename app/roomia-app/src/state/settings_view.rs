//! The Settings view's state, with no GPUI types: its pages, the rows each page shows, the edit in
//! progress and what the last save did.
//!
//! One page is one file. General lists `roomia_core::settings::FIELDS` (settings.json); Appearance
//! lists [`APPEARANCE`] (the theme file); Performance lists [`PERFORMANCE`] (hardware.toml) plus
//! the Graphics card row ([`gpu_row`]), a settings.json key the renderer reads at start; Room
//! lists `roomia_core::profile::fields` for the selected room's room.toml, compared with the
//! room's profile ([`RoomPage`]). Misc has one sub-tab per file. About has no file: the build and the
//! update check (`super::updates`).

use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

use anyhow::{Context as _, anyhow, ensure};
use chrono::Utc;
use roomia_core::{
    accounts::{self, account_dir},
    call_approval::Kind as ApprovalKind,
    instances,
    names::Names,
    pin::Reservation,
    profile::{
        self, Profile,
        custom::{self, Seen},
        fields::{self, FieldKind, FieldOrigin, RoomField, RoomFieldValue},
        leader,
    },
    quota::{self, Budgets, BudgetsFile, Period},
    roles,
    room::Room,
    route, sandbox_ack,
    settings::{
        self, ABOVE_DEFAULT_FIELDS, APPEARANCE, Applies, ApprovalTimeout, DEBUG_FIELDS,
        DECIMAL_ROWS, ICON_AGENTS, ICON_STYLES, ICONS_KEY, Kind, PERFORMANCE, ROUTING_FIELDS, Row,
        RowKind, SaveError, Settings, SettingsFile, THEME_FILE_KEY, TomlFile,
    },
    trust,
};

use super::{
    hardware, leader as app_leader,
    line_input::LineInput,
    room::Leader,
    settings_budgets::{self, BudgetInputs, BudgetRow, RoomInput},
    settings_controls::{Choice, Control, NumberState, Unit, ValueKind, pick_control_free},
    settings_models::{self, ModelAction},
    settings_roles::{
        self, AgentRoleInput, AgentRoleSetting, Outcome, RoleMenu, RolesPolicy, SeniorConfirmation,
    },
};
use crate::{theme::Theme, watch::FileWatch};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Page {
    General,
    Room,
    Models,
    Appearance,
    Performance,
    Misc,
    /// The build and the update check; no file.
    About,
}

impl Page {
    #[cfg(test)]
    pub const ALL: [Page; 7] = [
        Page::General,
        Page::Room,
        Page::Models,
        Page::Appearance,
        Page::Performance,
        Page::Misc,
        Page::About,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Page::General => "General",
            Page::Room => "Room",
            Page::Models => settings_models::text::page_title(),
            Page::Appearance => "Appearance",
            Page::Performance => "Performance",
            Page::Misc => "Misc",
            Page::About => "About",
        }
    }
}

/// User-facing strings for the Settings tabs and sub-tabs, routed through `roomia_i18n::t`.
pub mod text {
    use roomia_i18n::t;

    pub fn general() -> &'static str {
        t("settings.tab.general", "General")
    }
    pub fn room() -> &'static str {
        t("settings.tab.room", "Room")
    }
    pub fn agents() -> &'static str {
        t("settings.tab.agents", "Agents")
    }
    pub fn appearance() -> &'static str {
        t("settings.tab.appearance", "Appearance")
    }
    pub fn performance() -> &'static str {
        t("settings.tab.performance", "Performance")
    }
    pub fn misc() -> &'static str {
        t("settings.tab.misc", "Misc")
    }
    pub fn about() -> &'static str {
        t("settings.tab.about", "About")
    }
    pub fn app_and_rooms() -> &'static str {
        t("settings.sub.app_and_rooms", "App and rooms")
    }
    pub fn this_room() -> &'static str {
        t("settings.sub.this_room", "This room")
    }
    pub fn agent_routing() -> &'static str {
        t("settings.sub.agent_routing", "Agent routing")
    }
    pub fn profile_file() -> &'static str {
        t("settings.sub.profile_file", "Profile file")
    }
    pub fn hardware() -> &'static str {
        t("settings.sub.hardware", "Hardware")
    }
    pub fn budgets() -> &'static str {
        t("settings.sub.budgets", "Budgets")
    }
    pub fn trusted_folders() -> &'static str {
        t("settings.sub.trusted_folders", "Trusted folders")
    }
    pub fn advanced() -> &'static str {
        t("settings.sub.advanced", "Advanced")
    }
    pub fn notifications_and_terminal() -> &'static str {
        t(
            "settings.sub.notifications_and_terminal",
            "Notifications and terminal",
        )
    }
    pub fn display_names() -> &'static str {
        t("settings.sub.display_names", "Display names")
    }
    pub fn app_name() -> &'static str {
        t("settings.about.app_name", "Roomia")
    }
    pub fn stage_label(stage: roomia_core::stage::Stage) -> &'static str {
        match stage {
            roomia_core::stage::Stage::Prototype => {
                t("settings.about.stage.prototype", stage.label())
            }
            roomia_core::stage::Stage::Alpha => t("settings.about.stage.alpha", stage.label()),
            roomia_core::stage::Stage::Beta => t("settings.about.stage.beta", stage.label()),
            roomia_core::stage::Stage::Full => t("settings.about.stage.full", stage.label()),
        }
    }
    pub fn about_version(version: &str) -> String {
        format!("{} {version}", app_name())
    }
}

mod words {
    use roomia_i18n::t;

    pub fn agent_icons_must_be(styles: &str) -> String {
        t(
            "settings_view.agent_icons_must_be",
            "Agent icons must be one of {styles}.",
        )
        .replace("{styles}", styles)
    }
    pub fn app_setting() -> &'static str {
        t("settings_view.app_setting", "App setting")
    }
    pub fn chairs_everywhere() -> &'static str {
        t("settings_view.chairs_everywhere", "Chairs over all rooms")
    }
    pub fn chairs_everywhere_help() -> &'static str {
        t(
            "settings_view.chairs_everywhere_help",
            "Most jobs this agent runs at once, counted over all rooms.",
        )
    }
    pub fn default_model() -> &'static str {
        t("settings_view.default_model", "Usual model")
    }
    pub fn default_model_help() -> &'static str {
        t(
            "settings_view.default_model_help",
            "The status line hides a job's model when it is this one.",
        )
    }
    pub fn approval_quota() -> &'static str {
        t("settings_view.approval_quota", "Past the quota ask level")
    }
    pub fn approval_role() -> &'static str {
        t("settings_view.approval_role", "Above the highest role")
    }
    pub fn approval_caps() -> &'static str {
        t("settings_view.approval_caps", "Above the time limit")
    }
    pub fn approval_conversation() -> &'static str {
        t(
            "settings_view.approval_conversation",
            "Past the conversation limit",
        )
    }
    pub fn approval_help() -> &'static str {
        t(
            "settings_view.approval_help",
            "What to answer such a request from this agent: ask you, allow or deny.",
        )
    }
    pub fn not_whole_number(text: &str) -> String {
        t(
            "settings_view.not_whole_number",
            "{text} is not a whole number",
        )
        .replace("{text}", text)
    }
    pub fn not_number(text: &str) -> String {
        t("settings_view.not_number", "{text} is not a number").replace("{text}", text)
    }
    pub fn use_true_or_false_lower() -> &'static str {
        t("settings_view.use_true_or_false_lower", "use true or false")
    }
    pub fn no_reason_available() -> &'static str {
        t("settings_view.no_reason_available", "No reason available.")
    }
    pub fn profile_invalid(name: &str, reason: &str) -> String {
        t(
            "settings_view.profile_invalid",
            "Profile {name} is invalid: {reason}",
        )
        .replace("{name}", name)
        .replace("{reason}", reason)
    }
    pub fn marker_custom() -> &'static str {
        t("settings_view.marker_custom", "(custom)")
    }
    pub fn default_theme_label() -> &'static str {
        t("settings_view.default_theme_label", "Default (theme.toml)")
    }
    pub fn no_profile_named() -> &'static str {
        t(
            "settings_view.no_profile_named",
            "No profile: room.toml names none.",
        )
    }
    pub fn profile_cannot_be_used(error: &str) -> String {
        t(
            "settings_view.profile_cannot_be_used",
            "The room's profile cannot be used: {error}",
        )
        .replace("{error}", error)
    }
    pub fn reset_one(key: &str) -> String {
        t(
            "settings_view.reset_one",
            "{key} back to the profile's value",
        )
        .replace("{key}", key)
    }
    pub fn reset_all() -> &'static str {
        t(
            "settings_view.reset_all",
            "every setting back to the profile's value",
        )
    }
    pub fn keep_profile(name: &str) -> String {
        t(
            "settings_view.keep_profile",
            "room on profile {name}, its values kept",
        )
        .replace("{name}", name)
    }
    pub fn apply_profile(name: &str) -> String {
        t(
            "settings_view.apply_profile",
            "profile {name} applied to the room",
        )
        .replace("{name}", name)
    }
    pub fn saved_as_profile(name: &str) -> String {
        t("settings_view.saved_as_profile", "saved as profile {name}").replace("{name}", name)
    }
    pub fn debug_options() -> &'static str {
        t("settings_view.debug_options", "Debug options")
    }
    pub fn display_name() -> &'static str {
        t("settings_view.display_name", "Display name")
    }
    pub fn display_name_help() -> &'static str {
        t(
            "settings_view.display_name_help",
            "Shown instead of the account id in every room. Empty shows the id again.",
        )
    }
    pub fn no_agent_or_account() -> &'static str {
        t(
            "settings_view.no_agent_or_account",
            "No agent is installed and no account is registered.",
        )
    }
    pub fn agents_and_accounts() -> &'static str {
        t("settings_view.agents_and_accounts", "Agents and accounts")
    }
    pub fn use_true_or_false() -> &'static str {
        t("settings_view.use_true_or_false", "Use true or false.")
    }
    pub fn default_value(value: &str) -> String {
        t("settings_view.default_value", "Default: {value}").replace("{value}", value)
    }
    pub fn unset() -> &'static str {
        t("settings_view.unset", "Default")
    }
    pub fn no_room_at_start() -> &'static str {
        t("settings_view.no_room_at_start", "No room")
    }
    pub fn last_room_at_start() -> &'static str {
        t("settings_view.last_room_at_start", "Last open room")
    }
    pub fn default_automatic_leader() -> &'static str {
        t(
            "settings_view.default_automatic_leader",
            "Default: automatic detection",
        )
    }
    pub fn default_app_leader(name: &str) -> String {
        t(
            "settings_view.default_app_leader",
            "Default: {name} (General)",
        )
        .replace("{name}", name)
    }
    pub fn no_resolver_agent() -> &'static str {
        t("settings_view.no_resolver_agent", "Default: none")
    }
    pub fn default_review_agent() -> &'static str {
        t(
            "settings_view.default_review_agent",
            "Default: a light agent of another provider",
        )
    }
    pub fn default_review_model() -> &'static str {
        t(
            "settings_view.default_review_model",
            "Default: Haiku for Claude, else the agent's model",
        )
    }
    pub fn default_wiki_agent() -> &'static str {
        t(
            "settings_view.default_wiki_agent",
            "Default: a cheap available agent",
        )
    }
    pub fn default_note_agent() -> &'static str {
        t(
            "settings_view.default_note_agent",
            "Default: chosen by routing",
        )
    }
    pub fn default_agent_model() -> &'static str {
        t(
            "settings_view.default_agent_model",
            "Default: the agent's own model",
        )
    }
    pub fn section_room() -> &'static str {
        t("settings_view.section.room", "Room")
    }
    pub fn section_workspace() -> &'static str {
        t("settings_view.section.workspace", "Workspace")
    }
    pub fn section_calls() -> &'static str {
        t("settings_view.section.calls", "Calls")
    }
    pub fn section_mcp() -> &'static str {
        t("settings_view.section.mcp", "MCP")
    }
    pub fn section_merge() -> &'static str {
        t("settings_view.section.merge", "Merge queue")
    }
    pub fn section_tests() -> &'static str {
        t("settings_view.section.tests", "Tests")
    }
    pub fn section_check() -> &'static str {
        t("settings_view.section.check", "Check")
    }
    pub fn section_leader() -> &'static str {
        t("settings_view.section.leader", "Leader")
    }
    pub fn section_accounts() -> &'static str {
        t("settings_view.section.accounts", "Accounts")
    }
    pub fn section_lessons() -> &'static str {
        t("settings_view.section.lessons", "Lessons")
    }
    pub fn section_vault() -> &'static str {
        t("settings_view.section.vault", "Vault and wiki")
    }
    pub fn section_admission() -> &'static str {
        t("settings_view.section.admission", "Admission")
    }
    pub fn section_sandbox() -> &'static str {
        t("settings_view.section.sandbox", "Sandbox")
    }
    pub fn section_protect() -> &'static str {
        t("settings_view.section.protect", "Protected paths")
    }
    pub fn section_limits() -> &'static str {
        t("settings_view.section.limits", "Room budgets")
    }
    pub fn section_roles() -> &'static str {
        t("settings_view.section.roles", "Roles")
    }
}

/// The top tabs of the Settings window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    General,
    Room,
    Agents,
    Appearance,
    Performance,
    Misc,
    About,
}

impl Tab {
    pub const ALL: [Tab; 7] = [
        Tab::General,
        Tab::Room,
        Tab::Agents,
        Tab::Appearance,
        Tab::Performance,
        Tab::Misc,
        Tab::About,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Tab::General => text::general(),
            Tab::Room => text::room(),
            Tab::Agents => text::agents(),
            Tab::Appearance => text::appearance(),
            Tab::Performance => text::performance(),
            Tab::Misc => text::misc(),
            Tab::About => text::about(),
        }
    }

    /// The tab's sub-tabs in order; the first is the default.
    pub fn subs(self) -> &'static [SubTab] {
        match self {
            Tab::General => &[
                SubTab::AppAndRooms,
                SubTab::NotificationsAndTerminal,
                SubTab::GeneralAdvanced,
            ],
            Tab::Room => &[
                SubTab::ThisRoom,
                SubTab::AgentRouting,
                SubTab::ProfileFile,
                SubTab::RoomAdvanced,
            ],
            Tab::Agents => &[SubTab::Models, SubTab::DisplayNames, SubTab::AgentsAdvanced],
            Tab::Appearance => &[SubTab::Theme, SubTab::AppearanceAdvanced],
            Tab::Performance => &[SubTab::Hardware, SubTab::PerformanceAdvanced],
            Tab::Misc => &[
                SubTab::Budgets,
                SubTab::TrustedFolders,
                SubTab::MiscAdvanced,
            ],
            Tab::About => &[SubTab::About, SubTab::AboutAdvanced],
        }
    }

    pub fn default_sub(self) -> SubTab {
        self.subs()[0]
    }

    /// The sub-tab strip shows only when there is more than one to pick.
    pub fn has_strip(self) -> bool {
        self.subs().len() > 1
    }
}

/// One sub-tab: a slice of an old [`Page`] (and of its [`MiscTab`] for the Misc page's files).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubTab {
    /// The General rows for the app and the rooms, plus the hidden-rooms list. The
    /// notification, status-line and advanced rows are their own sub-tabs
    /// ([`settings_key_sub_tab`]).
    AppAndRooms,
    /// The `on_finish` and `statusline` rows of settings.json.
    NotificationsAndTerminal,
    /// The room's rows (room.toml).
    ThisRoom,
    /// routing.toml (the old Misc page's Routing file).
    AgentRouting,
    /// The room's profile bar: the profile, Reset all and Save as profile.
    ProfileFile,
    Models,
    /// The display names of the installed agents and registered accounts (names.json).
    DisplayNames,
    /// The theme file's rows.
    Theme,
    /// The Graphics card row and the hardware.toml rows.
    Hardware,
    /// Usage: budgets.toml.
    Budgets,
    /// The advanced settings.json rows.
    GeneralAdvanced,
    /// The advanced room.toml rows.
    RoomAdvanced,
    /// The advanced per-agent rows: routing.toml, chairs, models and approvals.
    AgentsAdvanced,
    /// The advanced rows of the theme file.
    AppearanceAdvanced,
    /// The advanced rows of hardware.toml.
    PerformanceAdvanced,
    TrustedFolders,
    /// The debug switches.
    MiscAdvanced,
    About,
    /// The `roomia` binary the app runs.
    AboutAdvanced,
}

impl SubTab {
    /// Whether the sub-tab lists its page's advanced rows; the others list the common ones.
    pub fn is_advanced(self) -> bool {
        matches!(
            self,
            SubTab::GeneralAdvanced
                | SubTab::RoomAdvanced
                | SubTab::AgentsAdvanced
                | SubTab::AppearanceAdvanced
                | SubTab::PerformanceAdvanced
                | SubTab::MiscAdvanced
                | SubTab::AboutAdvanced
        )
    }

    #[cfg(test)]
    pub const ALL: [SubTab; 19] = [
        SubTab::AppAndRooms,
        SubTab::NotificationsAndTerminal,
        SubTab::ThisRoom,
        SubTab::AgentRouting,
        SubTab::ProfileFile,
        SubTab::Models,
        SubTab::DisplayNames,
        SubTab::Theme,
        SubTab::Hardware,
        SubTab::Budgets,
        SubTab::GeneralAdvanced,
        SubTab::RoomAdvanced,
        SubTab::AgentsAdvanced,
        SubTab::AppearanceAdvanced,
        SubTab::PerformanceAdvanced,
        SubTab::TrustedFolders,
        SubTab::MiscAdvanced,
        SubTab::About,
        SubTab::AboutAdvanced,
    ];

    pub fn label(self) -> &'static str {
        match self {
            SubTab::AppAndRooms => text::app_and_rooms(),
            SubTab::NotificationsAndTerminal => text::notifications_and_terminal(),
            SubTab::ThisRoom => text::this_room(),
            SubTab::AgentRouting => text::agent_routing(),
            SubTab::ProfileFile => text::profile_file(),
            SubTab::Models => settings_models::text::page_title(),
            SubTab::DisplayNames => text::display_names(),
            SubTab::Theme => text::appearance(),
            SubTab::Hardware => text::hardware(),
            SubTab::Budgets => text::budgets(),
            SubTab::GeneralAdvanced
            | SubTab::RoomAdvanced
            | SubTab::AgentsAdvanced
            | SubTab::AppearanceAdvanced
            | SubTab::PerformanceAdvanced
            | SubTab::MiscAdvanced
            | SubTab::AboutAdvanced => text::advanced(),
            SubTab::TrustedFolders => text::trusted_folders(),
            SubTab::About => text::about(),
        }
    }

    pub fn tab(self) -> Tab {
        match self {
            SubTab::AppAndRooms | SubTab::NotificationsAndTerminal | SubTab::GeneralAdvanced => {
                Tab::General
            }
            SubTab::ThisRoom
            | SubTab::AgentRouting
            | SubTab::ProfileFile
            | SubTab::RoomAdvanced => Tab::Room,
            SubTab::Models | SubTab::DisplayNames | SubTab::AgentsAdvanced => Tab::Agents,
            SubTab::Theme | SubTab::AppearanceAdvanced => Tab::Appearance,
            SubTab::Hardware | SubTab::PerformanceAdvanced => Tab::Performance,
            SubTab::Budgets | SubTab::TrustedFolders | SubTab::MiscAdvanced => Tab::Misc,
            SubTab::About | SubTab::AboutAdvanced => Tab::About,
        }
    }

    /// The old page whose file, reload, save and watcher this sub-tab uses.
    pub fn page(self) -> Page {
        match self {
            SubTab::AppAndRooms
            | SubTab::NotificationsAndTerminal
            | SubTab::GeneralAdvanced
            | SubTab::AboutAdvanced => Page::General,
            SubTab::ThisRoom | SubTab::ProfileFile | SubTab::RoomAdvanced => Page::Room,
            SubTab::Models => Page::Models,
            SubTab::Theme | SubTab::AppearanceAdvanced => Page::Appearance,
            SubTab::Hardware | SubTab::PerformanceAdvanced => Page::Performance,
            SubTab::AgentRouting
            | SubTab::AgentsAdvanced
            | SubTab::DisplayNames
            | SubTab::Budgets
            | SubTab::TrustedFolders
            | SubTab::MiscAdvanced => Page::Misc,
            SubTab::About => Page::About,
        }
    }

    /// Which of the Misc page's files this sub-tab shows, when its page is Misc.
    pub fn misc_tab(self) -> Option<MiscTab> {
        match self {
            SubTab::AgentRouting | SubTab::AgentsAdvanced => Some(MiscTab::Routing),
            SubTab::DisplayNames => Some(MiscTab::Names),
            SubTab::Budgets => Some(MiscTab::Budgets),
            SubTab::TrustedFolders => Some(MiscTab::Trust),
            SubTab::MiscAdvanced => Some(MiscTab::Debug),
            _ => None,
        }
    }
}

/// The one sub-tab that lists a settings.json key, so a new field lands in exactly one place.
/// `theme_file` and `render.gpu` belong to the Appearance and Performance sub-tabs that own them
/// and `roomia_binary` to About; an advanced key is General's Advanced sub-tab; of the rest,
/// `on_finish` and `statusline` are the notifications and terminal rows and every other one is
/// an app and rooms row.
pub fn settings_key_sub_tab(key: &str) -> SubTab {
    let advanced = settings::field(key).is_some_and(|field| field.advanced)
        || DECIMAL_ROWS.iter().any(|row| row.key == key);
    if key == THEME_FILE_KEY {
        SubTab::Theme
    } else if key == GPU_KEY {
        SubTab::Hardware
    } else if key == "roomia_binary" {
        SubTab::AboutAdvanced
    } else if advanced {
        SubTab::GeneralAdvanced
    } else if key.starts_with("on_finish.") || key.starts_with("statusline.") {
        SubTab::NotificationsAndTerminal
    } else {
        SubTab::AppAndRooms
    }
}

/// The General page's rows: every key of settings.json, common and advanced.
pub fn general_rows() -> Vec<Row> {
    settings::FIELDS
        .iter()
        // The theme file and the graphics card are settings.json keys owned by another page
        // (Appearance and Performance), so General leaves them out.
        .filter(|field| field.key != THEME_FILE_KEY && field.key != GPU_KEY)
        .map(|field| {
            let (kind, unit) = match field.kind {
                Kind::Bool => (RowKind::Toggle, ""),
                Kind::Number { unit, .. } => (RowKind::Whole, unit),
                Kind::Choice(words) => (RowKind::Choice(words), ""),
                Kind::Text => (RowKind::Text, ""),
            };
            Row {
                key: field.key,
                label: field.label,
                kind,
                advanced: field.advanced,
                default: "",
                restart: field.applies == Applies::Restart,
                help: field.help,
                unit,
            }
        })
        .chain(DECIMAL_ROWS.iter().copied())
        .collect()
}

/// What the Agent icons row shows when the agents differ.
pub const MIXED_ICONS: &str = "mixed";

/// The style every listed agent has in `theme`: `cli` or `ai`, `mixed` when they differ, empty
/// when none is set (the icon job's default, `state::agent_icon`, applies).
fn icons_value(theme: &Theme) -> String {
    let styles: Vec<_> = ICON_AGENTS
        .iter()
        .map(|agent| theme.icons.get(*agent).map(|style| style.key()))
        .collect();
    match styles.first().copied().flatten() {
        Some(first) if styles.iter().all(|style| *style == Some(first)) => first.to_owned(),
        None if styles.iter().all(Option::is_none) => String::new(),
        _ => MIXED_ICONS.to_owned(),
    }
}

/// Whether the file sets the style of any listed agent.
pub fn icons_explicit(file: &TomlFile) -> bool {
    ICON_AGENTS
        .iter()
        .any(|agent| file.get(&format!("icons.{agent}")).is_some())
}

/// Writes `style` (`cli` or `ai`) on every listed agent's `icons.AGENT` key, or with `None`
/// removes those keys, in one save. Other keys of `[icons]` stay.
pub fn write_icons(
    file: &mut TomlFile,
    style: Option<&str>,
    check: impl Fn(&str) -> Result<(), String>,
) -> Result<(), SaveError> {
    if let Some(style) = style
        && !ICON_STYLES.contains(&style)
    {
        return Err(SaveError::Invalid(words::agent_icons_must_be(
            &ICON_STYLES.join(", "),
        )));
    }
    file.edit(
        |document| {
            let Some(style) = style else {
                if let Some(table) = document
                    .get_mut("icons")
                    .and_then(|item| item.as_table_like_mut())
                {
                    for agent in ICON_AGENTS {
                        table.remove(agent);
                    }
                    if table.is_empty() {
                        document.remove("icons");
                    }
                }
                return Ok(());
            };
            let item = document.entry("icons").or_insert_with(toml_edit::table);
            let table = item
                .as_table_like_mut()
                .ok_or_else(|| "icons must be a table".to_owned())?;
            for agent in ICON_AGENTS {
                table.insert(agent, toml_edit::value(style));
            }
            Ok(())
        },
        check,
    )
}

/// The Graphics card row's settings.json key. The renderer reads it at start, so it stays a
/// settings.json key even though the row sits on the Performance page.
pub const GPU_KEY: &str = "render.gpu";

/// The Graphics card row, taken from the same `settings::FIELDS` entry the General page would
/// show; the Performance page owns it (the renderer reads it at start). `auto` is the default.
pub fn gpu_row() -> Row {
    let field = settings::field(GPU_KEY).expect("render.gpu is a settings::FIELDS entry");
    let (kind, unit) = match field.kind {
        Kind::Bool => (RowKind::Toggle, ""),
        Kind::Number { unit, .. } => (RowKind::Whole, unit),
        Kind::Choice(words) => (RowKind::Choice(words), ""),
        Kind::Text => (RowKind::Text, ""),
    };
    Row {
        key: field.key,
        label: field.label,
        kind,
        advanced: false,
        default: "auto",
        restart: field.applies == Applies::Restart,
        help: field.help,
        unit,
    }
}

/// The Graphics card value in `settings`, as the row shows it.
pub fn gpu_value(settings: &Settings) -> String {
    settings.render.gpu.clone()
}

/// The Appearance page's rows of the theme file.
pub fn appearance_rows() -> Vec<Row> {
    APPEARANCE.to_vec()
}

/// The Performance page's rows for hardware.toml, with the Graphics card row (a settings.json key)
/// after the level and before the other rows.
pub fn performance_rows() -> Vec<Row> {
    let mut rows = PERFORMANCE.to_vec();
    rows.insert(1.min(rows.len()), gpu_row());
    rows
}

/// A Performance row's value as the config in use shows it.
pub fn performance_value(config: &hardware::HardwareConfig, key: &str) -> String {
    if key == "level" {
        return match config.level {
            hardware::HardwareLevel::Auto => "auto",
            hardware::HardwareLevel::Light => "light",
            hardware::HardwareLevel::Medium => "medium",
            hardware::HardwareLevel::High => "high",
            hardware::HardwareLevel::Max => "max",
        }
        .to_owned();
    }
    let knobs = &config.knobs;
    let preset = |preset| match preset {
        hardware::Preset::Light => "light",
        hardware::Preset::Medium => "medium",
        hardware::Preset::High => "high",
        hardware::Preset::Max => "max",
    };
    match key.strip_prefix("custom.").unwrap_or(key) {
        "auto.floor" => preset(config.auto.floor).to_owned(),
        "auto.ceiling" => preset(config.auto.ceiling).to_owned(),
        "graph.label_limit" => knobs.graph_label_limit.to_string(),
        "graph.shadow_limit" => knobs.graph_shadow_limit.to_string(),
        "motion.animations" => knobs.animations.to_string(),
        "effects.shadows" => match knobs.shadows {
            hardware::ShadowStyle::Flat => "flat",
            hardware::ShadowStyle::Soft => "soft",
            hardware::ShadowStyle::Full => "full",
        }
        .to_owned(),
        "live.poll_scale" => knobs.poll_scale.to_string(),
        "terminal.scrollback" => knobs.terminal_scrollback.to_string(),
        "memory.body_cache" => knobs.memory_body_cache.to_string(),
        _ => String::new(),
    }
}

/// A value for a row, before it becomes JSON or TOML.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Bool(bool),
    Whole(u64),
    Decimal(f64),
    Text(String),
    List(Vec<String>),
}

impl Value {
    /// The value typed into a row's input.
    pub fn parse(kind: RowKind, text: &str) -> Result<Self, String> {
        let text = text.trim();
        let parsed = settings::parse_row_text(kind, text).map_err(|error| match error {
            settings::TextError::Whole => words::not_whole_number(&format!("{text:?}")),
            settings::TextError::Decimal => words::not_number(&format!("{text:?}")),
            settings::TextError::Toggle => words::use_true_or_false_lower().into(),
        })?;
        Ok(match parsed {
            serde_json::Value::Bool(flag) => Value::Bool(flag),
            serde_json::Value::Number(number) => match number.as_u64() {
                Some(whole) if kind == RowKind::Whole => Value::Whole(whole),
                _ => Value::Decimal(number.as_f64().unwrap_or_default()),
            },
            serde_json::Value::Array(items) => Value::List(
                items
                    .iter()
                    .filter_map(|item| item.as_str().map(str::to_owned))
                    .collect(),
            ),
            _ => Value::Text(text.to_owned()),
        })
    }

    pub fn to_json(&self) -> serde_json::Value {
        match self {
            Value::Bool(flag) => (*flag).into(),
            Value::Whole(number) => (*number).into(),
            Value::Decimal(number) => (*number).into(),
            Value::Text(text) => text.clone().into(),
            Value::List(items) => items.clone().into(),
        }
    }

    pub fn to_toml(&self) -> toml_edit::Value {
        match self {
            Value::Bool(flag) => (*flag).into(),
            Value::Whole(number) => i64::try_from(*number).unwrap_or(i64::MAX).into(),
            Value::Decimal(number) => (*number).into(),
            Value::Text(text) => text.as_str().into(),
            Value::List(items) => items
                .iter()
                .map(String::as_str)
                .collect::<toml_edit::Array>()
                .into(),
        }
    }

    /// The value as a room setting.
    pub fn to_toml_value(&self) -> toml::Value {
        match self {
            Value::Bool(flag) => toml::Value::Boolean(*flag),
            Value::Whole(number) => {
                toml::Value::Integer(i64::try_from(*number).unwrap_or(i64::MAX))
            }
            Value::Decimal(number) => toml::Value::Float(*number),
            Value::Text(text) => toml::Value::String(text.clone()),
            Value::List(items) => {
                toml::Value::Array(items.iter().cloned().map(toml::Value::String).collect())
            }
        }
    }
}

/// A row's value as the app uses it now, as text for the row (a toggle reads `true`/`false`).
pub fn general_value(settings: &Settings, key: &str) -> String {
    settings
        .value(key)
        .map(|value| json_text(&value))
        .unwrap_or_default()
}

/// The same for a theme key, from the theme in use.
pub fn appearance_value(theme: &Theme, key: &str) -> String {
    if key == ICONS_KEY {
        return icons_value(theme);
    }
    let Ok(toml::Value::Table(root)) = toml::Value::try_from(theme) else {
        return String::new();
    };
    let mut value = &toml::Value::Table(root.clone());
    for part in key.split('.') {
        match value.get(part) {
            Some(inner) => value = inner,
            None => return String::new(),
        }
    }
    toml_text(value)
}

fn json_text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Array(items) => {
            items.iter().map(json_text).collect::<Vec<_>>().join(", ")
        }
        other => other.to_string(),
    }
}

fn toml_text(value: &toml::Value) -> String {
    match value {
        toml::Value::String(text) => text.clone(),
        toml::Value::Array(items) => items.iter().map(toml_text).collect::<Vec<_>>().join(", "),
        toml::Value::Float(number) => {
            // f32 values widen with noise (0.88 reads 0.8799999952316284).
            let short = format!("{:.4}", number);
            short.trim_end_matches('0').trim_end_matches('.').to_owned()
        }
        other => other.to_string(),
    }
}

/// A change to save: a new value, or the key removed so the default applies.
#[derive(Clone, Debug, PartialEq)]
pub enum Change {
    Set(Value),
    Reset,
}

/// What the last save or reload did, shown in the page's file header.
#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    Saved(&'static str),
    /// A Room page change that went through, described.
    Done(String),
    /// The file changed on disk since it was read; the change waits for Reload or Keep mine.
    Conflict {
        page: Page,
        key: &'static str,
        change: Change,
    },
    /// The same for a Room page change: room.toml or routing.toml changed on disk.
    RoomConflict(RoomAction),
    MiscConflict(MiscAction),
    ModelsConflict(ModelAction),
    Problem(String),
    Reloaded,
}

#[derive(Debug)]
pub struct SettingsView {
    pub page: Page,
    /// The open tab and sub-tab; `page` is always `sub.page()`.
    pub tab: Tab,
    pub sub: SubTab,
    /// The sub-tab last open in each tab (in `Tab::ALL` order), kept while the window is open.
    remembered: [SubTab; 7],
    /// The row whose text input is open, and its text.
    pub editing: Option<(String, LineInput)>,
    pub status: Option<Status>,
    /// A save or reload is running.
    pub busy: bool,
    /// The profile picked in the Room page's dropdown, while the dialog asks whether to keep the
    /// room's values or apply the profile.
    pub switch_to: Option<String>,
    /// The senior-without-sandbox confirmation that holds an edit, while it asks.
    pub senior: Option<SeniorPrompt>,
    /// The files the confirmation was last asked about (room.toml and routing.toml, hashed), so a
    /// file edit asks once, not on every reload.
    pub senior_asked: Option<String>,
    /// Whether each checkbox group's rows are open, by row key; absent means open.
    pub expanded: BTreeMap<String, bool>,
}

impl SettingsView {
    pub fn new() -> Self {
        settings_models::spawn_refresh_if_stale();
        Self {
            page: Page::General,
            tab: Tab::General,
            sub: SubTab::AppAndRooms,
            remembered: Tab::ALL.map(Tab::default_sub),
            editing: None,
            status: None,
            busy: false,
            switch_to: None,
            senior: None,
            senior_asked: None,
            expanded: BTreeMap::new(),
        }
    }

    pub fn show(&mut self, page: Page) {
        if self.page != page {
            self.page = page;
            self.editing = None;
            self.status = None;
            self.switch_to = None;
        }
    }

    /// Opens a tab on the sub-tab last open in it.
    #[cfg(test)]
    pub fn show_tab(&mut self, tab: Tab) {
        self.show_sub(self.remembered_sub(tab));
    }

    /// The sub-tab last open in `tab`, or its default.
    pub fn remembered_sub(&self, tab: Tab) -> SubTab {
        let index = Tab::ALL.iter().position(|t| *t == tab).unwrap_or(0);
        self.remembered[index]
    }

    /// Opens a sub-tab and remembers it for its tab. Another file's edit and status do not carry
    /// over.
    pub fn show_sub(&mut self, sub: SubTab) {
        let tab = sub.tab();
        if let Some(index) = Tab::ALL.iter().position(|t| *t == tab) {
            self.remembered[index] = sub;
        }
        if self.sub != sub {
            self.sub = sub;
            self.tab = tab;
            self.editing = None;
            self.status = None;
            self.switch_to = None;
        }
        self.show(sub.page());
    }

    /// Picking an invalid profile reports its reason and leaves the switch dialog closed.
    pub fn pick_profile(&mut self, profile: &profile::State, chosen: bool) {
        if !profile.valid {
            self.switch_to = None;
            let reason = profile
                .reason
                .as_deref()
                .unwrap_or_else(|| words::no_reason_available());
            self.status = Some(Status::Problem(words::profile_invalid(
                &profile.name,
                reason,
            )));
        } else if !chosen {
            self.switch_to = Some(profile.name.clone());
            self.status = None;
        }
    }

    /// Enter in the open input: its text, closing the input. While another save runs the input
    /// stays open with the text and this returns `None`, since the save would be dropped.
    pub fn submit(&mut self) -> Option<String> {
        if self.busy {
            return None;
        }
        self.editing.take().map(|(_, input)| input.text())
    }
}

/// The row of a page with this key.
pub fn find_row(page: Page, key: &str) -> Option<Row> {
    match page {
        Page::General => general_rows().into_iter().find(|row| row.key == key),
        Page::Appearance => APPEARANCE.iter().copied().find(|row| row.key == key),
        Page::Performance => PERFORMANCE
            .iter()
            .copied()
            .chain(std::iter::once(gpu_row()))
            .find(|row| row.key == key),
        Page::Room => fields::room_field(key).map(room_row),
        Page::Models | Page::Misc | Page::About => None,
    }
}

/// The Room page's text input for "Save as profile" (not a setting).
pub const SAVE_AS: &str = "room.save_as";
/// The Room page's profile dropdown (not a setting).
pub const PROFILE_MENU: &str = "room.profile";

/// A Room page row from core's field list, the one the setup questionnaire and the new-room form
/// share.
pub fn room_row(field: &'static RoomField) -> Row {
    let kind = match field.kind {
        FieldKind::Bool => RowKind::Toggle,
        FieldKind::Integer { .. } => RowKind::Whole,
        FieldKind::Duration | FieldKind::Text => RowKind::Text,
        FieldKind::Choice(words) => RowKind::Choice(words),
        FieldKind::StringList => RowKind::List,
    };
    Row {
        key: field.key,
        label: field.label,
        kind,
        advanced: fields::is_advanced(field.key),
        default: "",
        restart: field.applies == Applies::Restart,
        help: field.help,
        unit: "",
    }
}

/// A room setting's value as the row shows it; empty when unset.
pub fn room_value(value: Option<&toml::Value>) -> String {
    value.map(toml_text).unwrap_or_default()
}

/// `(custom)` for a setting that differs from the profile's value.
pub fn marker(row: &RoomFieldValue) -> Option<&'static str> {
    match row.origin {
        FieldOrigin::Profile => None,
        FieldOrigin::Custom | FieldOrigin::Leader => Some(words::marker_custom()),
    }
}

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

/// The room folder (the one holding room.toml) for a room the sidebar selected: the folder
/// itself, or its `.roomia` when it is the project folder.
pub fn room_folder(selected: &Path) -> PathBuf {
    let inner = selected.join(".roomia");
    if !selected.join("room.toml").is_file() && inner.join("room.toml").is_file() {
        inner
    } else {
        selected.to_owned()
    }
}

/// The Room page: the selected room's settings, compared with its profile.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomPage {
    /// The room folder.
    pub room: PathBuf,
    /// The room files as read; every write refuses when they changed on disk since.
    pub seen: Seen,
    /// The room's profile, `None` when room.toml names none or it cannot be read.
    pub profile: Option<String>,
    /// `profile X`, `profile X (custom)`, or why there is no profile to compare with.
    pub label: String,
    /// One per setting of core's field list, then the room's or profile's other settings
    /// (`limits.ACCOUNT.*`, `roles.ROLE.*`...).
    pub rows: Vec<RoomFieldValue>,
    /// The last logged change of each setting: when, by whom and why.
    pub last_change: BTreeMap<String, String>,
    /// Every profile with its validity and any reason the file cannot be used.
    pub profiles: Vec<profile::State>,
}

impl RoomPage {
    /// Reads the room at `room`. With `record`, as after a save, the room's difference file is
    /// brought up to date too.
    pub fn read(room: &Path, record: bool) -> Result<Self, String> {
        let text = |error: anyhow::Error| format!("{error:#}");
        let seen = Seen::read(room).map_err(text)?;
        let (profile, label) = match leader::room_profile_of(room) {
            Ok(Some(profile)) => {
                let difference = custom::compare(room, &profile, account_dir).map_err(text)?;
                if record {
                    custom::record(room, &difference).map_err(text)?;
                }
                (Some(profile), difference.label())
            }
            Ok(None) => (None, words::no_profile_named().to_owned()),
            Err(error) => (None, words::profile_cannot_be_used(&format!("{error:#}"))),
        };
        let rows = fields::for_room(room, profile.as_ref(), account_dir).map_err(text)?;
        let last_change = leader::history(room)
            .unwrap_or_default()
            .into_iter()
            .map(|change| {
                let when = change
                    .at
                    .with_timezone(&chrono::Local)
                    .format("%Y-%m-%d %H:%M");
                let line = format!("{when}, {}: {}", change.by, change.reason);
                (change.setting, line)
            })
            .collect();
        let profiles = profile::states().unwrap_or_default();
        Ok(Self {
            room: room.to_owned(),
            seen,
            profile: profile.map(|profile| profile.name),
            label,
            rows,
            last_change,
            profiles,
        })
    }

    /// The rows the page draws, each with its place in `rows`. A status line or finish notice
    /// setting that General shows is left to General; room.toml still overrides it.
    pub fn shown_rows(&self) -> impl Iterator<Item = (usize, &RoomFieldValue)> {
        self.rows.iter().enumerate().filter(|(_, row)| {
            !((row.key.starts_with("statusline.") || row.key.starts_with("on_finish."))
                && settings::field(&row.key).is_some())
        })
    }

    /// Whether any setting differs from the profile.
    pub fn differs(&self) -> bool {
        self.rows.iter().any(|row| marker(row).is_some())
    }
}

/// One collapsible section of Room > Advanced settings.
pub struct RoomSection<'a> {
    pub id: String,
    pub label: String,
    pub rows: Vec<(usize, &'a RoomFieldValue)>,
    pub custom_count: usize,
}

/// Section id for a room setting: its fixed `RoomField::section`, or the first segment of a
/// dynamic key such as `limits.claude.weekly_cap`.
pub fn room_section_key(row: &RoomFieldValue) -> &str {
    row.field
        .map(|field| field.section)
        .unwrap_or_else(|| row.key.split('.').next().unwrap_or("other"))
}

/// Human-readable title for a room setting section.
pub fn room_section_label(section: &str) -> String {
    match section {
        "room" => words::section_room().to_owned(),
        "workspace" => words::section_workspace().to_owned(),
        "calls" => words::section_calls().to_owned(),
        "mcp" => words::section_mcp().to_owned(),
        "merge" => words::section_merge().to_owned(),
        "tests" => words::section_tests().to_owned(),
        "check" => words::section_check().to_owned(),
        "leader" | "posture" => words::section_leader().to_owned(),
        "accounts" => words::section_accounts().to_owned(),
        "lessons" => words::section_lessons().to_owned(),
        "vault" => words::section_vault().to_owned(),
        "admission" => words::section_admission().to_owned(),
        "sandbox" => words::section_sandbox().to_owned(),
        "protect" => words::section_protect().to_owned(),
        "limits" => words::section_limits().to_owned(),
        "roles" => words::section_roles().to_owned(),
        other => other.to_owned(),
    }
}

/// Whether `row` matches every whitespace-separated word of `query` (case-insensitive) against
/// its key, label, help text or section title.
pub fn room_row_matches_filter(row: &RoomFieldValue, section_label: &str, query: &str) -> bool {
    let words: Vec<String> = query
        .split_whitespace()
        .map(|word| word.to_lowercase())
        .collect();
    if words.is_empty() {
        return true;
    }
    let key = row.key.to_lowercase();
    let label = row
        .field
        .map(|field| field.label.to_lowercase())
        .unwrap_or_default();
    let help = row
        .field
        .map(|field| field.help.to_lowercase())
        .unwrap_or_default();
    let section = section_label.to_lowercase();
    words.iter().all(|word| {
        key.contains(word) || label.contains(word) || help.contains(word) || section.contains(word)
    })
}

/// Groups the Room > Advanced rows into ordered collapsible sections, filtered by `query`.
pub fn group_room_advanced<'a>(page: &'a RoomPage, query: &str) -> Vec<RoomSection<'a>> {
    let mut sections: Vec<RoomSection<'a>> = Vec::new();
    for (index, row) in page
        .shown_rows()
        .filter(|(_, row)| fields::is_advanced(&row.key))
    {
        let id = room_section_key(row);
        let label = room_section_label(id);
        if !room_row_matches_filter(row, &label, query) {
            continue;
        }
        let custom = usize::from(marker(row).is_some());
        if let Some(existing) = sections.iter_mut().find(|section| section.id == id) {
            existing.rows.push((index, row));
            existing.custom_count += custom;
        } else {
            sections.push(RoomSection {
                id: id.to_owned(),
                label,
                rows: vec![(index, row)],
                custom_count: custom,
            });
        }
    }
    sections
}

/// A change the Room page asks roomia-core for. Each is logged in the room's
/// `profile-changes.jsonl` as `user (app)`.
#[derive(Clone, Debug, PartialEq)]
pub enum RoomAction {
    Set(&'static str, toml::Value),
    /// One setting back to the profile's value.
    Reset(String),
    /// Every setting back to the profile's values.
    ResetAll,
    /// The room on another profile, keeping its values (they show as custom).
    Keep(String),
    /// The room on another profile, taking every one of its values.
    Apply(String),
    /// The room's settings saved as a new profile, which the room then follows.
    SaveAs(String),
}

impl RoomAction {
    /// What the action did, for the status line.
    pub fn label(&self) -> String {
        match self {
            RoomAction::Set(key, _) => match fields::room_field(key) {
                Some(field) => field.label.to_owned(),
                None => (*key).to_owned(),
            },
            RoomAction::Reset(key) => words::reset_one(key),
            RoomAction::ResetAll => words::reset_all().into(),
            RoomAction::Keep(name) => words::keep_profile(name),
            RoomAction::Apply(name) => words::apply_profile(name),
            RoomAction::SaveAs(name) => words::saved_as_profile(name),
        }
    }

    /// Runs the action on the room at `room`, whose files were read as `seen` (`None`: read them
    /// now, for Keep mine). `current` is the room's profile.
    pub fn run(
        &self,
        room: &Path,
        seen: Option<Seen>,
        current: Option<&str>,
    ) -> anyhow::Result<()> {
        let seen = match seen {
            Some(seen) => seen,
            None => Seen::read(room)?,
        };
        let by = custom::BY_APP;
        let followed = || -> anyhow::Result<Profile> {
            let name = current.context("this room has no profile to go back to")?;
            Profile::load(name)
        };
        match self {
            // Picking the unset entry, or clearing a text whose empty form is no value.
            RoomAction::Set(key, value)
                if (is_chooser(key) || matches!(*key, "leader.view" | "room.min_free_mem"))
                    && value.as_str() == Some("") =>
            {
                custom::unset_room(room, key, &seen, by)?;
            }
            RoomAction::Set(key, value) => {
                custom::set_one(room, key, value.clone(), &seen, by)?;
            }
            RoomAction::Reset(key) => {
                custom::reset_one(room, &followed()?, account_dir, key, &seen, by)?;
            }
            RoomAction::ResetAll => {
                seen.check(room)?;
                custom::reset(room, &followed()?, account_dir, by)?;
            }
            RoomAction::Keep(name) => {
                custom::link(room, &Profile::load(name)?, &seen, by)?;
            }
            RoomAction::Apply(name) => {
                seen.check(room)?;
                let profile = Profile::load(name)?;
                let workspace = Room::open(room)?.workspace();
                let rendered = profile.render(room, account_dir)?;
                let routing = route::Settings::parse_at(&rendered.routing, room)?;
                let problems = profile.missing_agents(room, &workspace, &routing, true);
                ensure!(problems.is_empty(), "{}", problems.join("\n"));
                custom::apply(room, &profile, account_dir, &seen, by)?;
            }
            RoomAction::SaveAs(name) => {
                let base = match followed() {
                    Ok(profile) => profile,
                    Err(_) => Profile::load(profile::STANDARD)?,
                };
                profile::save_as(room, &base, account_dir, name, None)?;
                custom::link(room, &Profile::load(name)?, &seen, by)?;
            }
        }
        Ok(())
    }
}

/// An edit held back until the user answers the senior-without-sandbox question.
#[derive(Clone, Debug, PartialEq)]
pub enum PendingEdit {
    Routing(MiscAction),
    Room(RoomAction),
    /// routing.toml or room.toml changed outside the app: nothing of the user's to save.
    Disk,
}

/// Whose sandbox the edit puts in question.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SeniorScope {
    Agent(String),
    AllAgents,
}

const ROLE_KEYS: [&str; 4] = ["role", "default_role", "max_role", "roles"];

/// `(agent, key)` of a routing role row (`routing.AGENT.role` and its siblings).
fn role_row(key: &str) -> Option<(&str, &str)> {
    let (agent, field) = key.strip_prefix("routing.")?.split_once('.')?;
    ROLE_KEYS.contains(&field).then_some((agent, field))
}

impl PendingEdit {
    /// Which edits can give an agent a senior ceiling: a role row of one agent, the room's
    /// `[roles] senior` switch turned on, or a change already on disk.
    pub fn senior_scope(&self) -> Option<SeniorScope> {
        match self {
            PendingEdit::Routing(action) => {
                role_row(&action.key).map(|(agent, _)| SeniorScope::Agent(agent.to_owned()))
            }
            PendingEdit::Room(RoomAction::Set(key, toml::Value::Boolean(true)))
                if *key == roles::SENIOR_SWITCH =>
            {
                Some(SeniorScope::AllAgents)
            }
            PendingEdit::Disk => Some(SeniorScope::AllAgents),
            _ => None,
        }
    }
}

/// The question on screen: which agents, where the edit is in the dialog.
#[derive(Clone, Debug, PartialEq)]
pub struct SeniorPrompt {
    pub edit: PendingEdit,
    pub agents: Vec<String>,
    pub dialog: SeniorConfirmation,
    /// The room files the edit was made on; the save refuses when they changed since.
    pub seen: Option<Seen>,
}

impl SeniorPrompt {
    pub fn new(edit: PendingEdit, agents: Vec<String>, seen: Option<Seen>) -> Self {
        Self {
            edit,
            agents,
            dialog: SeniorConfirmation::new(),
            seen,
        }
    }
}

/// `text` with one routing key set (or removed), read the way the room reads routing.toml.
fn routing_with(
    text: &str,
    agent: &str,
    field: &str,
    value: Option<&toml::Value>,
) -> anyhow::Result<String> {
    let mut document: toml_edit::DocumentMut = text.parse().context("reading routing.toml")?;
    roles::canonicalize_routing(document.as_table_mut());
    let table = document
        .as_table_mut()
        .entry(agent)
        .or_insert_with(toml_edit::table)
        .as_table_like_mut()
        .with_context(|| format!("routing.toml: {agent} is not a table"))?;
    match value {
        Some(value) => {
            let value: toml_edit::Value = value.to_string().parse()?;
            table.insert(field, toml_edit::Item::Value(value));
            if field == "role" {
                roles::drop_legacy_role_keys(table);
            }
        }
        None => {
            table.remove(field);
        }
    }
    Ok(document.to_string())
}

/// The routing and role policy the room would have once `edit` is saved, with the sandbox of
/// `sandbox_on` agents required.
fn proposed_state(
    room: &Path,
    seen: &Seen,
    edit: &PendingEdit,
    sandbox_on: &[String],
) -> anyhow::Result<(route::Settings, roles::Policy)> {
    let mut text = seen.routing_text().to_owned();
    if let PendingEdit::Routing(action) = edit
        && let Some((agent, field)) = role_row(&action.key)
    {
        text = routing_with(&text, agent, field, action.value.as_ref())?;
    }
    let required = toml::Value::String("required".into());
    for agent in sandbox_on {
        text = routing_with(&text, agent, "sandbox", Some(&required))?;
    }
    let routing = route::Settings::parse_at(&text, room)?;
    let mut policy = roles::Policy::load(&Room::open(room)?)?;
    if let PendingEdit::Room(RoomAction::Set(_, toml::Value::Boolean(on))) = edit {
        policy.senior = *on;
    }
    Ok((routing, policy))
}

/// The agents the edit would leave senior without a sandbox and without a recorded
/// confirmation. Empty: save as usual.
pub fn senior_gate(room: &Path, seen: &Seen, edit: &PendingEdit) -> anyhow::Result<Vec<String>> {
    let Some(scope) = edit.senior_scope() else {
        return Ok(Vec::new());
    };
    let (routing, policy) = proposed_state(room, seen, edit, &[])?;
    let candidates = match scope {
        SeniorScope::Agent(agent) => vec![agent],
        SeniorScope::AllAgents => {
            sandbox_ack::senior_without_sandbox(&routing, &policy, policy.trusted)
        }
    };
    let room = Room::open(room)?;
    let mut agents = Vec::new();
    for agent in candidates {
        if sandbox_ack::needs_confirmation(&agent, &room, &routing, &policy)? {
            agents.push(agent);
        }
    }
    Ok(agents)
}

/// A fingerprint of the two room files, to ask about one change once.
pub fn senior_stamp(room: &Path) -> anyhow::Result<String> {
    use std::hash::{Hash, Hasher};
    let seen = Seen::read(room)?;
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (room, seen.room_text(), seen.routing_text()).hash(&mut hasher);
    Ok(format!("{:016x}", hasher.finish()))
}

fn record_difference(room: &Path) -> anyhow::Result<()> {
    if let Some(profile) = leader::room_profile_of(room)? {
        let difference = custom::compare(room, &profile, account_dir)?;
        custom::record(room, &difference)?;
    }
    Ok(())
}

fn save_pending(room: &Path, seen: &Seen, edit: &PendingEdit) -> anyhow::Result<()> {
    match edit {
        PendingEdit::Disk => Ok(()),
        PendingEdit::Routing(action) => {
            match &action.value {
                Some(value) => {
                    custom::set_one(room, &action.key, value.clone(), seen, custom::BY_APP)?;
                }
                None => {
                    custom::unset_routing(room, &action.key, seen, custom::BY_APP)?;
                }
            }
            Ok(())
        }
        PendingEdit::Room(RoomAction::Set(key, value)) => {
            custom::set_one(room, key, value.clone(), seen, custom::BY_APP)?;
            Ok(())
        }
        PendingEdit::Room(other) => Err(anyhow!("{} waits for no confirmation", other.label())),
    }
}

/// Carries out what the dialog decided. `seen` is the room as the edit was made on (`None`: read
/// it now). Cancelled touches nothing. Turning the sandbox on writes each agent's `sandbox` row
/// as required, then the held edit, each against files read just before. Continuing without it
/// records the user's confirmation with core, then saves the held edit.
pub fn run_senior(
    room: &Path,
    seen: Option<Seen>,
    prompt: &SeniorPrompt,
    outcome: Outcome,
) -> anyhow::Result<()> {
    if outcome == Outcome::Cancelled {
        return Ok(());
    }
    let mut first = seen;
    let mut next = || -> anyhow::Result<Seen> {
        match first.take() {
            Some(seen) => Ok(seen),
            None => Seen::read(room),
        }
    };
    match outcome {
        Outcome::Cancelled => {}
        Outcome::SeniorWithSandbox => {
            let required = toml::Value::String("required".into());
            for agent in &prompt.agents {
                let key = format!("routing.{agent}.sandbox");
                custom::set_one(room, &key, required.clone(), &next()?, custom::BY_APP)?;
            }
            save_pending(room, &next()?, &prompt.edit)?;
        }
        Outcome::SeniorWithoutSandbox => {
            let seen = next()?;
            let (routing, policy) = proposed_state(room, &seen, &prompt.edit, &[])?;
            let opened = Room::open(room)?;
            for agent in &prompt.agents {
                sandbox_ack::confirm(agent, &opened, &routing, &policy)?;
            }
            save_pending(room, &seen, &prompt.edit)?;
        }
    }
    record_difference(room)
}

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

    fn path(self, room: Option<&Path>) -> anyhow::Result<Option<PathBuf>> {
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

fn routing_fields(adapter: &str) -> impl Iterator<Item = Row> + '_ {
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
    watches: Vec<FileWatch>,
    read_at: Instant,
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
    file: MiscFile,
}

enum MiscFile {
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
                    "tiers" if !value.is_empty() => details.push(format!("tiers: {value}")),
                    "chairs_total" if !value.is_empty() => {
                        details.push(format!("all-room chairs: {value}"));
                    }
                    "limits.five_hour" if !value.is_empty() => {
                        details.push(format!("5 h cap: {value}"));
                    }
                    "limits.weekly" if !value.is_empty() => {
                        details.push(format!("weekly cap: {value}"));
                    }
                    "models" if !value.is_empty() => details.push(format!("models: {value}")),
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
    fn plain(field: Row, key: String, value: String, editable: bool) -> Self {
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

impl MiscSource {
    pub fn read(&self) -> MiscRead {
        let room = self.room.as_deref().map(room_folder);
        let path = if self.tab == MiscTab::Debug {
            self.theme
                .clone()
                .map(Some)
                .context("HOME or XDG_CONFIG_HOME is required to save the theme")
        } else {
            self.tab.path(room.as_deref())
        };
        let mut watches = Vec::new();
        let mut watch = |path| {
            let mut file = FileWatch::new(Some(path));
            file.changed();
            watches.push(file);
        };
        if let Ok(Some(path)) = &path {
            watch(path.clone());
            if self.tab == MiscTab::Budgets {
                watch(path.with_file_name("budgets"));
                if let Ok(path) = trust::path() {
                    watch(path);
                }
            }
        }
        // The Display names rows come from the account registry too, so a change there rereads.
        if self.tab == MiscTab::Names
            && let Ok(path) = accounts::store()
        {
            watch(path);
        }
        if matches!(self.tab, MiscTab::Budgets | MiscTab::Routing) {
            if let Ok(path) = accounts::store() {
                watch(path);
            }
            if self.tab == MiscTab::Routing
                && let Some(settings_path) = settings::path()
            {
                watch(settings_path);
            }
            if let Some(room) = &room {
                watch(room.join("room.toml"));
                if self.tab == MiscTab::Budgets {
                    watch(room.join("routing.toml"));
                } else if let (Ok(dir), Ok(text)) = (
                    profile::dir(),
                    std::fs::read_to_string(room.join("room.toml")),
                ) && let Ok(Some(name)) = profile::room_profile(&text)
                {
                    watch(dir.join(format!("{name}.toml")));
                }
            }
        }
        let read = (|| {
            let path = path.as_ref().map_err(|error| anyhow!("{error:#}"))?;
            match self.tab {
                MiscTab::Budgets => read_budgets(
                    path.as_deref().context("No budget file path.")?,
                    room.as_deref(),
                )
                .map(MiscData::Editable),
                MiscTab::Routing => read_routing(room.as_deref()).map(MiscData::Editable),
                MiscTab::Debug => {
                    read_debug(path.as_deref().context("No theme path.")?).map(MiscData::Editable)
                }
                MiscTab::Names => read_names().map(MiscData::Editable),
                MiscTab::Trust => Ok(MiscData::Trusted(trust::entries()?.into_iter().collect())),
            }
        })();
        MiscRead {
            path: path.ok().flatten(),
            data: read.map_err(|error| format!("{error:#}")),
            watches,
            read_at: Instant::now(),
        }
    }
}

fn read_debug(path: &Path) -> anyhow::Result<MiscEditable> {
    let file = settings::TomlFile::load(path)?;
    let rows: Vec<MiscRow> = DEBUG_FIELDS
        .iter()
        .map(|field| MiscRow {
            // A key in the file can be reset away.
            resettable: file.get(field.key).is_some(),
            // Anything but a true boolean reads as off.
            ..MiscRow::plain(
                *field,
                field.key.to_owned(),
                file.get(field.key)
                    .and_then(|item| item.as_bool())
                    .unwrap_or(false)
                    .to_string(),
                true,
            )
        })
        .collect();
    Ok(MiscEditable {
        groups: vec![MiscGroup {
            name: words::debug_options().into(),
            note: None,
            rows,
            windows: Vec::new(),
            pin_mark: None,
        }],
        notices: Vec::new(),
        file: MiscFile::Debug(Box::new(file)),
    })
}

/// The row every Display names entry shares; the account id is the row's key.
fn name_row() -> Row {
    Row {
        key: "name",
        label: words::display_name(),
        kind: RowKind::Text,
        restart: false,
        help: words::display_name_help(),
        advanced: false,
        default: "",
        unit: "",
    }
}

fn read_names() -> anyhow::Result<MiscEditable> {
    let names = Names::load();
    let rows = name_rows(&name_row_ids(), &names);
    let note = rows
        .is_empty()
        .then(|| words::no_agent_or_account().to_owned());
    Ok(MiscEditable {
        groups: vec![MiscGroup {
            name: words::agents_and_accounts().into(),
            note,
            rows,
            windows: Vec::new(),
            pin_mark: None,
        }],
        notices: Vec::new(),
        file: MiscFile::Names,
    })
}

/// One editable row per account id, showing the name `names` gives it (the id itself when the
/// account was never renamed).
fn name_rows(ids: &[String], names: &Names) -> Vec<MiscRow> {
    ids.iter()
        .map(|id| MiscRow::plain(name_row(), id.clone(), names.show(id).to_owned(), true))
        .collect()
}

/// The account ids a display name can be set for, in `roomia account` order: the installed
/// built-in agents, then the registered accounts.
fn name_row_ids() -> Vec<String> {
    installed_agents()
        .into_iter()
        .chain(accounts::all().into_iter().map(|account| account.name))
        .collect()
}

/// Every id `roomia account rename` accepts: all built-in agents, installed or not, and the
/// registered accounts.
fn account_ids() -> Vec<String> {
    route::Settings::default()
        .agents()
        .map(str::to_owned)
        .chain(accounts::all().into_iter().map(|account| account.name))
        .collect()
}

/// The built-in agents whose commands are on PATH.
fn installed_agents() -> Vec<String> {
    let settings = route::Settings::default();
    let workspace = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/"));
    settings
        .agents()
        .filter(|name| {
            instances::Instance::resolve_at(&workspace, &settings, name)
                .is_ok_and(|instance| instance.commands_found(&workspace))
        })
        .map(str::to_owned)
        .collect()
}

fn read_budgets(path: &Path, room: Option<&Path>) -> anyhow::Result<MiscEditable> {
    let file = BudgetsFile::load(path)?;
    let budgets = Budgets::load(room);
    let routing = room.map(route::Settings::load).transpose();
    let mut accounts = BTreeMap::new();
    if let (Some(room), Ok(Some(settings))) = (room, &routing) {
        for instance in instances::quota_instances_or_skip(room, settings, &mut Vec::new()) {
            accounts
                .entry(instance.account_name().to_owned())
                .or_insert_with(|| {
                    (
                        instance.adapter().name().to_owned(),
                        instance.dir().map(Path::to_owned),
                    )
                });
        }
    }
    for account in accounts::all() {
        accounts
            .entry(account.name)
            .or_insert((account.service, Some(account.dir)));
    }
    for adapter in ["claude", "codex", "agy"] {
        let dir = quota::primary_dir(adapter);
        let name = dir
            .as_deref()
            .and_then(|dir| instances::registered_name(adapter, dir))
            .unwrap_or_else(|| adapter.to_owned());
        accounts
            .entry(name)
            .or_insert_with(|| (adapter.to_owned(), dir));
    }
    for name in file.budgets().accounts().chain(budgets.accounts()) {
        accounts.entry(name.to_owned()).or_default();
    }
    let room_text = room.and_then(|room| std::fs::read_to_string(room.join("room.toml")).ok());
    let room_limits = room_text
        .as_deref()
        .and_then(|text| text.parse::<toml::Table>().ok());
    // A room that writes limits and is not trusted has its overrides skipped by the reader.
    let trusted = room_limits
        .as_ref()
        .is_none_or(|table| !table.contains_key("limits"))
        || room
            .and_then(|room| Room::open(room).ok())
            .and_then(|room| trust::is_trusted(&room).ok())
            .unwrap_or(false);
    let room_cap = |account: &str, period: Period| -> Option<u8> {
        let value = room_limits
            .as_ref()?
            .get("limits")?
            .get(account)?
            .get(format!("{}_cap", period.key()))?
            .as_integer()?;
        u8::try_from(value).ok()
    };
    let groups = accounts
        .into_iter()
        .map(|(name, (adapter, dir))| {
            let limits = match (room, &routing) {
                (Some(room), Ok(Some(settings))) => {
                    Some(settings.account_limits(room, &adapter, &name, dir.as_deref(), &budgets))
                }
                _ => None,
            };
            let note = budgets
                .error(&name)
                .or_else(|| budgets.warning(&name))
                .map(str::to_owned);
            let periods = if adapter.is_empty() {
                settings_budgets::PERIODS.to_vec()
            } else {
                settings_budgets::periods_for(&adapter)
            };
            let windows = periods
                .into_iter()
                .map(|period| {
                    let applied = limits.as_ref().and_then(|limits| limits.for_period(period));
                    let live = budgets.room_override(&name, period);
                    let inputs = BudgetInputs {
                        general_cap: file.budgets().cap(&name, period),
                        general_ask: file.budgets().ask(&name, period),
                        room: match live {
                            Some(cap) => Some(RoomInput {
                                cap,
                                until_text: applied.and_then(|limit| limit.until.clone()),
                                until: None,
                            }),
                            // A written override the reader skipped: only an untrusted room
                            // counts, since an expired one just falls back.
                            None if !trusted => room_cap(&name, period).map(|cap| RoomInput {
                                cap,
                                until_text: None,
                                until: None,
                            }),
                            None => None,
                        },
                        trusted: live.is_some() || trusted,
                        routing_cap: applied
                            .filter(|limit| limit.routing_cap.is_some())
                            .map(|limit| limit.cap),
                    };
                    BudgetRow::resolve(&name, period, &inputs, Utc::now())
                })
                .collect();
            MiscGroup {
                name,
                note,
                rows: Vec::new(),
                windows,
                pin_mark: None,
            }
        })
        .collect();
    let budget_text = std::fs::read_to_string(file.path()).unwrap_or_default();
    let budget_name = file
        .path()
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("budgets.toml");
    let mut files = vec![(budget_name, budget_text.as_str())];
    if let Some(text) = room_text.as_deref() {
        files.push(("room.toml", text));
    }
    let notices = settings_budgets::ignored_key_notices(&files);
    Ok(MiscEditable {
        file: MiscFile::Budgets(Box::new(file)),
        notices,
        groups,
    })
}

fn read_routing(room: Option<&Path>) -> anyhow::Result<MiscEditable> {
    let registered: Vec<String> = accounts::all()
        .into_iter()
        .map(|account| account.name)
        .collect();
    read_routing_with(room, settings::path().as_deref(), &registered)
}

/// The kinds of request a standing approval answers, with their row's label.
fn approval_kinds() -> [(ApprovalKind, &'static str); 4] {
    [
        (ApprovalKind::QuotaAsk, words::approval_quota()),
        (ApprovalKind::Role, words::approval_role()),
        (ApprovalKind::Caps, words::approval_caps()),
        (
            ApprovalKind::ConversationLimit,
            words::approval_conversation(),
        ),
    ]
}

/// An agent's advanced rows of settings.json: its chairs over all rooms, the status line's model
/// and the standing approvals.
fn agent_rows(name: &str, file: Option<&SettingsFile>) -> Vec<MiscRow> {
    let row = |key: &'static str, label: &'static str, kind: RowKind, help: &'static str| Row {
        key,
        label,
        kind,
        restart: false,
        help,
        advanced: true,
        default: "",
        unit: "",
    };
    let saved = |row: Row, key: String, value: Option<String>, unset: &str| MiscRow {
        resettable: value.is_some(),
        ..MiscRow::plain(
            row,
            key,
            value.unwrap_or_else(|| unset.to_owned()),
            file.is_some(),
        )
    };
    let settings = file.map(SettingsFile::settings);
    let mut rows = vec![
        saved(
            row(
                "chairs_total",
                words::chairs_everywhere(),
                RowKind::Whole,
                words::chairs_everywhere_help(),
            ),
            format!("chairs.{name}"),
            settings
                .and_then(|settings| settings.chairs.get(name))
                .map(ToString::to_string),
            "",
        ),
        saved(
            row(
                "default_model",
                words::default_model(),
                RowKind::Text,
                words::default_model_help(),
            ),
            format!("statusline.default_models.{name}"),
            settings.and_then(|settings| settings.statusline.default_models.get(name).cloned()),
            "",
        ),
    ];
    rows.extend(approval_kinds().map(|(kind, label)| {
        let decision = settings
            .and_then(|settings| settings.approvals.accounts.get(name)?.get(kind.name()))
            .map(|decision| match decision {
                ApprovalTimeout::Allow => "allow".to_owned(),
                ApprovalTimeout::Deny => "deny".to_owned(),
            });
        saved(
            row(
                "approval",
                label,
                RowKind::Choice(&["ask", "allow", "deny"]),
                words::approval_help(),
            ),
            format!("approvals.accounts.{name}.{}", kind.name()),
            decision,
            "ask",
        )
    }));
    rows
}

fn agent_role_setting(fields: Option<&toml::Table>) -> AgentRoleSetting {
    let text = |key: &str| {
        fields
            .and_then(|table| table.get(key))
            .and_then(toml::Value::as_str)
            .map(str::to_owned)
    };
    let roles = fields
        .and_then(|table| table.get("roles"))
        .and_then(toml::Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::to_owned)
                .collect()
        });
    AgentRoleSetting {
        role: text("role"),
        default_role: text("default_role"),
        max_role: text("max_role"),
        roles,
    }
}

fn read_routing_with(
    room: Option<&Path>,
    settings_path: Option<&Path>,
    registered_accounts: &[String],
) -> anyhow::Result<MiscEditable> {
    let settings_file = settings_path
        .map(settings::SettingsFile::load)
        .transpose()?
        .map(Box::new);

    let (seen, table, routing_settings, markers, mut accounts) = if let Some(room) = room {
        let seen = Seen::read(room)?;
        let mut document: toml_edit::DocumentMut = seen
            .routing_text()
            .parse()
            .context("reading routing.toml")?;
        roomia_core::roles::canonicalize_routing(document.as_table_mut());
        let table: toml::Table =
            toml::from_str(&document.to_string()).context("reading routing.toml")?;
        let routing_settings = route::Settings::parse_at(seen.routing_text(), room)?;
        let profile = profile::room_profile(seen.room_text())?
            .map(|name| Profile::load(&name))
            .transpose()?;
        let difference = profile
            .as_ref()
            .map(|profile| custom::compare(room, profile, account_dir))
            .transpose()?;
        let mut accounts: BTreeSet<_> = routing_settings.agents().map(str::to_owned).collect();
        let mut markers = BTreeMap::new();
        if let Some(difference) = difference {
            for (changes, marker) in [
                (difference.custom, words::marker_custom()),
                (difference.leader, words::marker_custom()),
            ] {
                for setting in changes {
                    if setting
                        .path
                        .first()
                        .is_some_and(|section| section == "routing")
                    {
                        accounts.insert(setting.path[1].clone());
                        markers.insert(setting.name(), marker);
                    }
                }
            }
        }
        (
            Some((room.to_owned(), seen)),
            Some(table),
            Some(routing_settings),
            markers,
            accounts,
        )
    } else {
        let defaults = route::Settings::default();
        let accounts: BTreeSet<_> = defaults.agents().map(str::to_owned).collect();
        (None, None, None, BTreeMap::new(), accounts)
    };

    for account in registered_accounts {
        accounts.insert(account.clone());
    }

    let role_policy = room
        .and_then(|room| Room::open(room).ok())
        .and_then(|opened| roles::Policy::load(&opened).ok());
    let roles_policy = RolesPolicy {
        senior: role_policy
            .as_ref()
            .map_or(roles::SENIOR_DEFAULT, |policy| policy.senior),
    };
    let trusted = role_policy.as_ref().is_some_and(|policy| policy.trusted);
    let pin_state = settings_models::load_pin_state(room);
    let groups = accounts
        .into_iter()
        .map(|name| {
            let mut rows: Vec<MiscRow> = ABOVE_DEFAULT_FIELDS
                .iter()
                .map(|field| {
                    let kind = field.key.strip_prefix("above_default.").unwrap_or_default();
                    let key = format!("above_default.{name}.{kind}");
                    let saved = settings_file
                        .as_ref()
                        .and_then(|file| file.explicit(&key))
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(field.default)
                        .to_owned();
                    MiscRow::plain(*field, key, saved, settings_file.is_some())
                })
                .collect();

            if let Some(settings) = &routing_settings {
                let adapter = settings.adapter(&name);
                let fields = table
                    .as_ref()
                    .and_then(|table| table.get(&name))
                    .and_then(toml::Value::as_table);
                rows.extend(
                    routing_fields(adapter.unwrap_or(&name))
                        .map(|field| {
                            let key = format!("routing.{name}.{}", field.key);
                            let marker = markers.get(&key).copied();
                            let raw = fields.and_then(|fields| match field.key.split_once('.') {
                                Some((parent, child)) => fields.get(parent)?.get(child),
                                None => fields.get(field.key),
                            });
                            let value = match (field.key, raw) {
                                ("adapter", _) => adapter.unwrap_or_default().to_owned(),
                                ("config_dir", _) => settings
                                    .config_dir(&name)
                                    .map_or_else(String::new, |dir| dir.display().to_string()),
                                ("models" | "args", Some(raw)) if raw.is_array() => raw.to_string(),
                                ("monthly_cap" | "pace_credits", Some(raw)) => raw.to_string(),
                                (_, Some(raw)) => room_value(Some(raw)),
                                ("tiers", None) => settings.ranking(&name).map_or_else(
                                    String::new,
                                    |(tiers, _, _)| {
                                        tiers
                                            .iter()
                                            .map(|tier| tier.name())
                                            .collect::<Vec<_>>()
                                            .join(", ")
                                    },
                                ),
                                ("enabled", None) => settings
                                    .ranking(&name)
                                    .is_some_and(|(_, enabled, _)| enabled)
                                    .to_string(),
                                ("weight", None) => settings
                                    .ranking(&name)
                                    .map_or_else(String::new, |(_, _, weight)| weight.to_string()),
                                _ => String::new(),
                            };
                            let (field, role_menu) = if field.key == "role" {
                                let menu = RoleMenu::new(
                                    &AgentRoleInput {
                                        agent: &name,
                                        adapter: adapter.unwrap_or(&name),
                                        setting: agent_role_setting(fields),
                                    },
                                    roles_policy,
                                    trusted,
                                );
                                (
                                    Row {
                                        label: settings_roles::text::highest_role_label(),
                                        help: settings_roles::text::highest_role_help(),
                                        ..field
                                    },
                                    Some(menu),
                                )
                            } else {
                                (field, None)
                            };
                            MiscRow {
                                marker,
                                resettable: field.advanced && raw.is_some(),
                                role: role_menu,
                                ..MiscRow::plain(
                                    field,
                                    key,
                                    value,
                                    adapter.is_some()
                                        && !matches!(field.key, "adapter" | "config_dir"),
                                )
                            }
                        })
                        .filter(|row| adapter.is_some() || row.marker.is_some()),
                );
            }
            rows.extend(agent_rows(&name, settings_file.as_deref()));
            let pin_mark = if pin_state.pinned.contains(&name) {
                Some(PinMark::Pinned)
            } else {
                pin_state
                    .reservations
                    .get(&name)
                    .cloned()
                    .map(PinMark::Reserved)
            };
            MiscGroup {
                name,
                note: None,
                rows,
                windows: Vec::new(),
                pin_mark,
            }
        })
        .collect();
    Ok(MiscEditable {
        notices: Vec::new(),
        file: MiscFile::Routing {
            room: seen,
            settings_file,
        },
        groups,
    })
}

/// A single row edit. An empty optional value removes the override.
#[derive(Clone, Debug, PartialEq)]
pub struct MiscAction {
    pub key: String,
    pub value: Option<toml::Value>,
}

impl MiscAction {
    /// The save of one budget window: cap and ask threshold written together, or the window
    /// removed when both are empty.
    pub fn budget_pair(account: &str, period: Period, cap: Option<i64>, ask: Option<i64>) -> Self {
        let mut table = toml::Table::new();
        if let Some(cap) = cap {
            table.insert("cap".into(), toml::Value::Integer(cap));
        }
        if let Some(ask) = ask {
            table.insert("ask".into(), toml::Value::Integer(ask));
        }
        Self {
            key: format!("{account}.{}", period.key()),
            value: Some(toml::Value::Table(table)),
        }
    }

    pub fn from_text(tab: MiscTab, key: &str, row: Row, text: &str) -> anyhow::Result<Self> {
        let text = text.trim();
        let value = match (tab, row.key, text.is_empty()) {
            (_, _, true) if row.kind != RowKind::List => None,
            (MiscTab::Routing, "models", _) if text == "any" => Some(text.into()),
            (MiscTab::Routing, "limits.five_hour" | "limits.weekly", _) if text == "none" => {
                Some(text.into())
            }
            (MiscTab::Routing, "args" | "models", _) => {
                let value = leader::value_from_text(text);
                ensure!(
                    value
                        .as_array()
                        .is_some_and(|items| items.iter().all(toml::Value::is_str)),
                    "Enter a TOML array of strings, for example [\"first\", \"second\"]."
                );
                Some(value)
            }
            _ if row.kind == RowKind::Whole => Some(toml::Value::Integer(
                text.parse().context("Enter a whole number.")?,
            )),
            _ => Some(
                Value::parse(row.kind, text)
                    .map_err(|error| anyhow!(error))?
                    .to_toml_value(),
            ),
        };
        Ok(Self {
            key: key.to_owned(),
            value,
        })
    }

    /// The agents this edit would leave senior without a sandbox and without a recorded
    /// confirmation, with the room files the edit was made on (`None`: read them at the save).
    /// `None` when the edit is no role edit or nothing needs asking.
    pub fn senior_gate(
        &self,
        page: &MiscEditable,
        keep_mine: bool,
    ) -> anyhow::Result<Option<(Vec<String>, Option<Seen>)>> {
        let edit = PendingEdit::Routing(self.clone());
        let MiscFile::Routing {
            room: Some((room, seen)),
            ..
        } = &page.file
        else {
            return Ok(None);
        };
        if edit.senior_scope().is_none() {
            return Ok(None);
        }
        let seen = if keep_mine { None } else { Some(seen.clone()) };
        let read = match &seen {
            Some(seen) => seen.clone(),
            None => Seen::read(room)?,
        };
        let agents = senior_gate(room, &read, &edit)?;
        Ok((!agents.is_empty()).then_some((agents, seen)))
    }

    /// Saves the edit.
    pub fn run(&self, page: &MiscEditable, keep_mine: bool) -> anyhow::Result<()> {
        match &page.file {
            MiscFile::Debug(file) => {
                let mut file = if keep_mine {
                    settings::TomlFile::load(file.path())?
                } else {
                    (**file).clone()
                };
                let check = |text: &str| crate::theme::Theme::parse(text).map(drop);
                match &self.value {
                    Some(toml::Value::Boolean(flag)) => file.set(&self.key, (*flag).into(), check),
                    Some(_) => Err(SaveError::Invalid(words::use_true_or_false().into())),
                    None => file.unset(&self.key, check),
                }?;
                Ok(())
            }
            MiscFile::Names => {
                // The row's key is the account id; an empty name shows the id again, which is
                // what `roomia account rename` writes for it.
                let name = self
                    .value
                    .as_ref()
                    .map(|value| value.as_str().context("Display name must be text."))
                    .transpose()?
                    .unwrap_or(self.key.as_str());
                roomia_core::names::rename(&self.key, name, &account_ids())
            }
            MiscFile::Budgets(file) => {
                let mut file = if keep_mine {
                    BudgetsFile::load(file.path())?
                } else {
                    (**file).clone()
                };
                self.save_budget(&mut file)
            }
            MiscFile::Routing {
                room,
                settings_file,
            } => {
                let in_settings = [
                    "above_default.",
                    "chairs.",
                    "statusline.default_models.",
                    "approvals.accounts.",
                ]
                .iter()
                .any(|prefix| self.key.starts_with(prefix));
                if in_settings {
                    let file = settings_file
                        .as_deref()
                        .context("HOME or XDG_CONFIG_HOME is required to save settings.json")?;
                    let mut file = if keep_mine {
                        settings::SettingsFile::load(file.path())?
                    } else {
                        file.clone()
                    };
                    if let Some(approval) = self.key.strip_prefix("approvals.accounts.") {
                        let (account, kind) = approval
                            .rsplit_once('.')
                            .context("Missing approval kind.")?;
                        let (kind, _) = approval_kinds()
                            .into_iter()
                            .find(|(known, _)| known.name() == kind)
                            .context("Unknown approval kind.")?;
                        let decision = match self.value.as_ref().and_then(toml::Value::as_str) {
                            None | Some("ask") => None,
                            Some("allow") => Some(ApprovalTimeout::Allow),
                            Some("deny") => Some(ApprovalTimeout::Deny),
                            Some(_) => return Err(anyhow!("Use ask, allow or deny.")),
                        };
                        file.set_approval_policy(account, kind, decision)?;
                    } else if let Some(value) = &self.value {
                        file.set(&self.key, serde_json::to_value(value)?)?;
                    } else {
                        file.unset(&self.key)?;
                    }
                    return Ok(());
                }
                let (room, seen) = room
                    .as_ref()
                    .context("No room selected in the main window.")?;
                let fresh;
                let seen = if keep_mine {
                    fresh = Seen::read(room)?;
                    &fresh
                } else {
                    seen
                };
                if let Some(value) = &self.value {
                    custom::set_one(room, &self.key, value.clone(), seen, custom::BY_APP)?;
                } else {
                    custom::unset_routing(room, &self.key, seen, custom::BY_APP)?;
                }
                if let Some(profile) = leader::room_profile_of(room)? {
                    let difference = custom::compare(room, &profile, account_dir)?;
                    custom::record(room, &difference)?;
                }
                Ok(())
            }
        }
    }

    fn save_budget(&self, file: &mut BudgetsFile) -> anyhow::Result<()> {
        if file.changed_on_disk()? {
            return Err(SaveError::ChangedOnDisk.into());
        }
        let (account, field) = self.key.split_once('.').context("Missing budget field.")?;
        // A window key (`account.weekly`) carries both values: one save writes the pair.
        if let Ok(period) = Period::parse(field) {
            let table = self
                .value
                .as_ref()
                .and_then(toml::Value::as_table)
                .context("Missing budget pair.")?;
            let value = |key| table.get(key).and_then(toml::Value::as_integer);
            return settings_budgets::save_pair(file, account, period, value("cap"), value("ask"));
        }
        let (period, editing_ask) = budget_field(field).context("Unknown budget field.")?;
        let percent = |suffix, editing| {
            let key = format!("{}_{suffix}", period.key());
            let integer = if editing {
                self.value.as_ref().map(toml::Value::as_integer)
            } else {
                file.configured(account, &key)
                    .map(toml_edit::Value::as_integer)
            };
            integer.map(|value| budget_percent(&key, value)).transpose()
        };
        let ask = percent("ask", editing_ask)?;
        let cap = percent("cap", !editing_ask)?;
        file.set_window(account, period, ask, cap)?;
        Ok(())
    }
}

fn budget_percent(key: &str, value: Option<i64>) -> anyhow::Result<u8> {
    value
        .and_then(|value| u8::try_from(value).ok())
        .with_context(|| format!("{key} must be an integer from 1 to 100"))
}

#[cfg(test)]
mod tests {
    use super::super::settings_roles::{SeniorWithoutSandbox, Step};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::{env, fs, process::Command};

    use super::*;
    use roomia_core::{call_policy::RoomPolicy, settings::BUDGET_FIELDS};

    fn mapped_row(kind: RowKind) -> Row {
        Row {
            key: "test.key",
            label: "Test",
            kind,
            advanced: false,
            default: "",
            restart: false,
            help: "",
            unit: "",
        }
    }

    #[test]
    fn a_toggle_row_gets_the_switch() {
        assert_eq!(row_control(&mapped_row(RowKind::Toggle)), Control::Switch);
    }

    #[test]
    fn a_fixed_choice_row_gets_the_dropdown() {
        let row = mapped_row(RowKind::Choice(&["a", "b"]));
        assert_eq!(row_control(&row), Control::DropdownOther);
        let theme = mapped_row(RowKind::ThemeFile);
        assert_eq!(row_control(&theme), Control::DropdownOther);
    }

    #[test]
    fn a_closed_list_gets_checkboxes() {
        let mut row = mapped_row(RowKind::List);
        row.key = "roles";
        assert_eq!(row_control(&row), Control::Checkboxes);
    }

    #[test]
    fn a_free_list_gets_the_ordered_list() {
        let row = mapped_row(RowKind::List);
        assert_eq!(row_control(&row), Control::OrderedList);
    }

    #[test]
    fn a_sized_whole_gets_the_number_field() {
        let mut row = mapped_row(RowKind::Whole);
        row.unit = "s";
        assert_eq!(
            row_control(&row),
            Control::Number {
                min: 0,
                max: u64::MAX,
                unit: Some(Unit::Seconds),
            }
        );
        row.key = "custom.build.scratch_ram_mb";
        assert_eq!(
            row_control(&row),
            Control::Number {
                min: 0,
                max: u64::MAX,
                unit: Some(Unit::Megabytes),
            }
        );
    }

    #[test]
    fn kinds_without_a_typed_control_keep_the_text_field() {
        assert_eq!(row_control(&mapped_row(RowKind::Text)), Control::Text);
        assert_eq!(row_control(&mapped_row(RowKind::Decimal)), Control::Text);
        // A count has no unit, so no number field either.
        assert_eq!(row_control(&mapped_row(RowKind::Whole)), Control::Text);
        // A number the field cannot hold ("none") keeps the text field too.
        let mut row = mapped_row(RowKind::Whole);
        row.unit = "s";
        assert!(number_state(&row, "none").is_none());
        assert!(number_state(&row, "30").is_some());
    }

    #[test]
    fn every_sub_tab_belongs_to_one_tab_and_maps_to_one_page() {
        let listed: Vec<SubTab> = Tab::ALL
            .iter()
            .flat_map(|tab| tab.subs().to_vec())
            .collect();
        assert_eq!(listed.len(), SubTab::ALL.len());
        for sub in SubTab::ALL {
            assert_eq!(listed.iter().filter(|s| **s == sub).count(), 1, "{sub:?}");
            assert!(sub.tab().subs().contains(&sub), "{sub:?}");
            assert!(!sub.label().is_empty());
            // A Misc-page sub-tab names its file; no other sub-tab does.
            assert_eq!(
                sub.misc_tab().is_some(),
                sub.page() == Page::Misc,
                "{sub:?}"
            );
        }
    }

    #[test]
    fn no_old_page_or_misc_file_is_lost() {
        for page in Page::ALL {
            assert!(
                SubTab::ALL.iter().any(|sub| sub.page() == page),
                "{page:?} has no sub-tab"
            );
        }
        for tab in MiscTab::ALL {
            assert!(
                SubTab::ALL.iter().any(|sub| sub.misc_tab() == Some(tab)),
                "{tab:?} has no sub-tab"
            );
        }
    }

    #[test]
    fn default_sub_tab_is_the_first_and_strips_show_for_several() {
        assert_eq!(Tab::General.default_sub(), SubTab::AppAndRooms);
        assert_eq!(Tab::Room.default_sub(), SubTab::ThisRoom);
        assert_eq!(Tab::Agents.default_sub(), SubTab::Models);
        assert_eq!(Tab::Appearance.default_sub(), SubTab::Theme);
        assert_eq!(Tab::Performance.default_sub(), SubTab::Hardware);
        assert_eq!(Tab::Misc.default_sub(), SubTab::Budgets);
        assert_eq!(Tab::Misc.default_sub().misc_tab(), Some(MiscTab::default()));
        assert_eq!(Tab::About.default_sub(), SubTab::About);
        // Every tab has an Advanced sub-tab, last, so every tab shows its strip.
        for tab in Tab::ALL {
            assert!(tab.has_strip(), "{tab:?}");
            assert!(tab.subs().last().unwrap().is_advanced(), "{tab:?}");
            assert!(!tab.default_sub().is_advanced(), "{tab:?}");
        }
        assert_eq!(SettingsView::new().sub, Tab::General.default_sub());
    }

    #[test]
    fn the_settings_json_rows_split_by_key_into_their_sub_tabs() {
        // The split is by key prefix (`settings_key_sub_tab`), never row position.
        assert_eq!(
            settings_key_sub_tab("on_finish.report"),
            SubTab::NotificationsAndTerminal
        );
        assert_eq!(
            settings_key_sub_tab("statusline.icons"),
            SubTab::NotificationsAndTerminal
        );
        assert_eq!(settings_key_sub_tab("startup.room"), SubTab::AppAndRooms);
        assert_eq!(
            settings_key_sub_tab("close.confirm_running"),
            SubTab::AppAndRooms
        );
        assert_eq!(settings_key_sub_tab("posture.mode"), SubTab::AppAndRooms);
        assert_eq!(settings_key_sub_tab(THEME_FILE_KEY), SubTab::Theme);
        assert_eq!(settings_key_sub_tab(GPU_KEY), SubTab::Hardware);
        assert_eq!(settings_key_sub_tab("roomia_binary"), SubTab::AboutAdvanced);
        for key in [
            "poll.room_ms",
            "close.cancel_wait_s",
            "posture.tight_used",
            "quota.refresh_timeout_s",
            "terminal.quit_grace_ms",
            "garden.max_parallel",
            "statusline.keep_prompts",
            "on_finish.leave_after",
        ] {
            assert_eq!(settings_key_sub_tab(key), SubTab::GeneralAdvanced, "{key}");
        }
    }

    /// Whether `sub` lists a settings.json key, mirroring the row filters of the file pages.
    fn sub_tab_shows_key(sub: SubTab, key: &str) -> bool {
        match sub {
            SubTab::Theme => key == THEME_FILE_KEY,
            SubTab::Hardware => key == GPU_KEY,
            SubTab::AppAndRooms
            | SubTab::NotificationsAndTerminal
            | SubTab::GeneralAdvanced
            | SubTab::AboutAdvanced => {
                key != THEME_FILE_KEY && key != GPU_KEY && settings_key_sub_tab(key) == sub
            }
            _ => false,
        }
    }

    #[test]
    fn every_settings_field_is_claimed_by_exactly_one_sub_tab() {
        for field in settings::FIELDS {
            let subs: Vec<SubTab> = SubTab::ALL
                .into_iter()
                .filter(|sub| sub_tab_shows_key(*sub, field.key))
                .collect();
            assert_eq!(subs, [settings_key_sub_tab(field.key)], "{}", field.key);
        }
    }

    #[test]
    fn display_name_rows_show_the_name_each_id_resolves_to() {
        let ids = vec!["claude".to_owned(), "claude2".to_owned()];
        let names = Names::from_pairs([("claude2", "work")]);
        let rows = name_rows(&ids, &names);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.editable));
        assert_eq!(rows[0].key, "claude");
        assert_eq!(rows[0].value, "claude");
        assert_eq!(rows[1].key, "claude2");
        assert_eq!(rows[1].value, "work");
        // An empty field clears the name: the action saves no value.
        let action = MiscAction::from_text(MiscTab::Names, "claude2", name_row(), "").unwrap();
        assert_eq!(action.key, "claude2");
        assert_eq!(action.value, None);
        let action =
            MiscAction::from_text(MiscTab::Names, "claude2", name_row(), "dayjob").unwrap();
        assert_eq!(action.value, Some(toml::Value::String("dayjob".into())));
    }

    #[test]
    fn about_version_and_stage_labels_match_core_stage() {
        assert_eq!(text::about_version("0.13.0"), "Roomia 0.13.0");
        assert_eq!(
            text::stage_label(roomia_core::stage::Stage::Prototype),
            "Prototype"
        );
        assert_eq!(text::stage_label(roomia_core::stage::Stage::Alpha), "Alpha");
        assert_eq!(text::stage_label(roomia_core::stage::Stage::Beta), "Beta");
        assert_eq!(text::stage_label(roomia_core::stage::Stage::Full), "Full");
        assert_eq!(
            text::stage_label(roomia_core::stage::CURRENT),
            roomia_core::stage::CURRENT.label()
        );
    }

    #[test]
    fn each_tab_remembers_its_sub_tab() {
        let mut view = SettingsView::new();
        view.show_sub(SubTab::ProfileFile);
        assert_eq!((view.tab, view.page), (Tab::Room, Page::Room));
        view.show_tab(Tab::Agents);
        assert_eq!(view.sub, SubTab::Models);
        view.show_sub(SubTab::DisplayNames);
        view.show_tab(Tab::Room);
        assert_eq!(view.sub, SubTab::ProfileFile);
        view.show_tab(Tab::Agents);
        assert_eq!(view.sub, SubTab::DisplayNames);
        assert_eq!(view.page, Page::Misc);
    }

    #[test]
    fn misc_field_lists_cover_budget_windows_and_applicable_routing_options() {
        assert_eq!(
            BUDGET_FIELDS.iter().map(|row| row.key).collect::<Vec<_>>(),
            ["five_hour_ask", "five_hour_cap", "weekly_ask", "weekly_cap"]
        );
        assert_eq!(
            budget_field("five_hour_ask"),
            Some((Period::FiveHour, true))
        );
        assert_eq!(budget_field("weekly_cap"), Some((Period::Weekly, false)));
        assert_eq!(budget_field("weekly_other"), None);

        let keys = |adapter| {
            routing_fields(adapter)
                .map(|row| row.key)
                .collect::<BTreeSet<_>>()
        };
        let codex = keys("codex");
        assert_eq!(codex.len(), routing_fields("codex").count());
        assert!(codex.contains("limits.five_hour") && codex.contains("sandbox"));
        assert!(!codex.contains("model"));
        assert!(!codex.contains("plan"));
        assert!(keys("copilot").contains("plan"));
        assert!(keys("local").contains("backend"));
        assert!(keys("local").contains("url") && keys("local").contains("power"));
        assert!(!keys("codex").contains("url") && !keys("codex").contains("power"));
        assert!(!keys("agy").contains("limits.five_hour"));
    }

    #[test]
    fn misc_row_input_preserves_signed_weights_and_literal_arguments() -> anyhow::Result<()> {
        let field = |key| {
            ROUTING_FIELDS
                .iter()
                .find(|row| row.key == key)
                .copied()
                .unwrap()
        };
        let routing = |key, text| MiscAction::from_text(MiscTab::Routing, key, field(key), text);
        assert_eq!(
            routing("weight", "-3")?.value,
            Some(toml::Value::Integer(-3))
        );
        assert!(routing("weight", "9223372036854775808").is_err());
        assert!(routing("args", "[1]").is_err());
        let args = routing("args", r#"["a,b", "two words"]"#)?.value.unwrap();
        assert_eq!(
            args.as_array()
                .unwrap()
                .iter()
                .filter_map(toml::Value::as_str)
                .collect::<Vec<_>>(),
            ["a,b", "two words"]
        );
        assert_eq!(routing("effort", "")?.value, None);
        assert!(budget_percent("weekly_cap", Some(-1)).is_err());
        assert!(budget_percent("weekly_cap", Some(256)).is_err());
        Ok(())
    }

    #[test]
    fn budget_edits_validate_against_the_other_value_in_the_window() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("budgets.toml");
        let mut file = BudgetsFile::load(&path)?;
        let cap = |value| MiscAction {
            key: "codex.weekly_cap".into(),
            value: Some(toml::Value::Integer(value)),
        };
        let ask = |value| MiscAction {
            key: "codex.weekly_ask".into(),
            value: Some(toml::Value::Integer(value)),
        };
        assert!(
            ask(1)
                .save_budget(&mut file)
                .unwrap_err()
                .to_string()
                .contains("requires")
        );
        cap(70).save_budget(&mut file)?;
        let error = ask(70).save_budget(&mut file).unwrap_err();
        assert!(format!("{error:#}").contains("must be less than"));
        ask(69).save_budget(&mut file)?;
        assert!(cap(101).save_budget(&mut file).is_err());
        assert_eq!(file.budgets().ask("codex", Period::Weekly), Some(69));
        assert_eq!(file.budgets().cap("codex", Period::Weekly), Some(70));
        Ok(())
    }

    #[test]
    fn a_budget_pair_action_writes_both_keys_or_none() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("budgets.toml");
        let mut file = BudgetsFile::load(&path)?;
        MiscAction::budget_pair("codex", Period::Weekly, Some(80), Some(60))
            .save_budget(&mut file)?;
        let saved = fs::read_to_string(&path)?;
        assert!(saved.contains("weekly_cap = 80") && saved.contains("weekly_ask = 60"));
        let refused = MiscAction::budget_pair("codex", Period::Weekly, Some(50), Some(60))
            .save_budget(&mut file);
        assert!(format!("{:#}", refused.unwrap_err()).contains("must be less than"));
        assert_eq!(fs::read_to_string(&path)?, saved);
        Ok(())
    }

    #[test]
    fn routing_marks_profile_differences_and_refuses_a_stale_edit() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let profile = Profile::load(profile::STANDARD)?;
        let rendered = profile.render(dir.path(), |_| Ok(None))?;
        std::fs::write(dir.path().join("room.toml"), rendered.room)?;
        std::fs::write(dir.path().join("routing.toml"), rendered.routing)?;
        let action = MiscAction {
            key: "routing.codex.weight".into(),
            value: Some(toml::Value::Integer(13)),
        };
        let page = read_routing_with(Some(dir.path()), None, &[])?;
        action.run(&page, false)?;
        let error = action.run(&page, false).unwrap_err();
        assert!(custom::changed_on_disk(&error), "{error:#}");
        let fresh = read_routing_with(Some(dir.path()), None, &[])?;
        let row = fresh
            .groups
            .iter()
            .flat_map(|group| &group.rows)
            .find(|row| row.key == action.key)
            .unwrap();
        assert_eq!(row.marker, Some("(custom)"));
        assert_eq!(row.value, "13");
        Ok(())
    }

    #[test]
    fn routing_editor_shows_one_chip_per_account_and_saves_the_mode_above_a_limit()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let settings_path = dir.path().join("settings.json");
        let registered = vec!["claude2".to_owned(), "claude3".to_owned()];
        let page = read_routing_with(None, Some(&settings_path), &registered)?;
        let chips: Vec<&str> = page
            .groups
            .iter()
            .map(|group| group.name.as_str())
            .collect();
        for account in ["claude", "claude2", "claude3", "codex", "agy"] {
            assert!(
                chips.contains(&account),
                "missing chip for {account}: {chips:?}"
            );
        }

        // The mode above a limit shows `ask` until the file says otherwise, and saves.
        let mode = routing_row(&page, "above_default.claude2.role").unwrap();
        assert_eq!(mode.value, "ask");
        let deny = MiscAction::from_text(MiscTab::Routing, &mode.key, mode.field, "deny")?;
        deny.run(&page, false)?;
        // A second save against the same snapshot sees the disk change.
        let stale = deny.run(&page, false).unwrap_err();
        assert!(custom::changed_on_disk(&stale), "{stale:#}");
        let saved = settings::SettingsFile::load(&settings_path)?;
        assert_eq!(
            saved.settings().above_modes("claude2", "claude2").role,
            settings::AboveDefault::Deny
        );
        Ok(())
    }

    #[test]
    fn the_debug_switch_round_trips_through_the_theme_file_and_a_bad_value_reads_off() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("theme.toml");
        let source = MiscSource {
            tab: MiscTab::Debug,
            room: None,
            theme: Some(path.clone()),
        };
        let value = |source: &MiscSource| {
            let read = source.read();
            let Ok(MiscData::Editable(page)) = read.data else {
                panic!("the debug tab did not read");
            };
            assert_eq!(page.groups[0].name, "Debug options");
            (page.groups[0].rows[0].value.clone(), page)
        };
        // No file: the switch is listed, off.
        assert_eq!(value(&source).0, "false");
        std::fs::write(&path, "[debug]\nfps_overlay = false\n").unwrap();
        let (off, page) = value(&source);
        assert_eq!(off, "false");
        let on = MiscAction {
            key: "debug.fps_overlay".into(),
            value: Some(toml::Value::Boolean(true)),
        };
        on.run(&page, false).unwrap();
        assert!(
            crate::theme::Theme::parse(&std::fs::read_to_string(&path).unwrap())
                .unwrap()
                .debug
                .fps_overlay
        );
        let (now, page) = value(&source);
        assert_eq!(now, "true");
        let off_again = MiscAction {
            key: "debug.fps_overlay".into(),
            value: Some(toml::Value::Boolean(false)),
        };
        off_again.run(&page, false).unwrap();
        assert_eq!(value(&source).0, "false");
        // A bad value reads as off, in the row and in the theme.
        std::fs::write(&path, "[debug]\nfps_overlay = \"yes\"\n").unwrap();
        assert_eq!(value(&source).0, "false");
        assert!(
            !crate::theme::Theme::parse("[debug]\nfps_overlay = 3\n")
                .unwrap()
                .debug
                .fps_overlay
        );
        assert!(!crate::theme::Theme::default().debug.fps_overlay);
    }

    #[test]
    fn general_rows_follow_core_fields() {
        let rows = general_rows();
        assert_eq!(rows.len(), settings::FIELDS.len() - 2 + DECIMAL_ROWS.len());
        assert!(find_row(Page::General, THEME_FILE_KEY).is_none());
        // The graphics card is a Performance row, not a General one.
        assert!(find_row(Page::General, GPU_KEY).is_none());
        let tab = find_row(Page::General, "startup.tab").unwrap();
        assert_eq!(tab.kind, RowKind::Choice(&["leader", "jobs", "memory"]));
        assert!(find_row(Page::General, "startup.room").unwrap().restart);
        assert_eq!(find_row(Page::General, "poll.room_ms").unwrap().unit, "ms");
        assert_eq!(general_value(&Settings::default(), "poll.room_ms"), "1000");
        assert_eq!(general_value(&Settings::default(), "startup.tab"), "leader");
        assert_eq!(
            general_value(&Settings::default(), "close.confirm_running"),
            "true"
        );
    }

    #[test]
    fn appearance_rows_name_real_theme_keys_and_values_survive_a_write() {
        let theme = Theme::default();
        // Icon styles have no value until the theme sets one; the icon job's default applies.
        assert_eq!(appearance_value(&theme, ICONS_KEY), "");
        let mut theme = theme;
        assert_eq!(APPEARANCE[0].key, THEME_FILE_KEY);
        for agent in ICON_AGENTS {
            theme
                .icons
                .insert(agent.to_owned(), crate::theme::IconStyle::Ai);
        }
        assert_eq!(appearance_value(&theme, ICONS_KEY), "ai");
        for row in APPEARANCE[1..].iter().filter(|row| row.key != ICONS_KEY) {
            assert!(
                !appearance_value(&theme, row.key).is_empty(),
                "{} has no value",
                row.key
            );
            // Writing the shown value back gives a theme that parses to the same value.
            let value = Value::parse(row.kind, &appearance_value(&theme, row.key)).unwrap();
            let mut document = toml_edit::DocumentMut::new();
            let (table, key) = row.key.split_once('.').unwrap_or(("", row.key));
            if table.is_empty() {
                document[key] = toml_edit::value(value.to_toml());
            } else {
                document[table][key] = toml_edit::value(value.to_toml());
            }
            let back = Theme::parse(&document.to_string())
                .unwrap_or_else(|error| panic!("{}: {error}", row.key));
            assert_eq!(
                appearance_value(&back, row.key),
                appearance_value(&theme, row.key),
                "{}",
                row.key
            );
        }
        assert_eq!(appearance_value(&theme, "transparency.opacity"), "0.88");
        assert_eq!(
            appearance_value(&theme, "layout.tabs"),
            "leader, jobs, memory, project"
        );
    }

    fn theme_check(text: &str) -> Result<(), String> {
        crate::theme::Theme::parse(text).map(drop)
    }

    fn toml_check(text: &str) -> Result<(), String> {
        toml::from_str::<toml::Table>(text)
            .map(drop)
            .map_err(|error| error.to_string())
    }

    fn keys(rows: &[Row]) -> Vec<&'static str> {
        rows.iter().map(|row| row.key).collect()
    }

    /// The rows the page's own sub-tab lists, without the advanced ones.
    fn common(rows: &[Row]) -> Vec<Row> {
        rows.iter().copied().filter(|row| !row.advanced).collect()
    }

    /// A room with the standard profile's files, for the routing page.
    fn standard_room(dir: &Path) -> anyhow::Result<()> {
        let profile = Profile::load(profile::STANDARD)?;
        let rendered = profile.render(dir, |_| Ok(None))?;
        std::fs::write(dir.join("room.toml"), rendered.room)?;
        std::fs::write(dir.join("routing.toml"), rendered.routing)?;
        Ok(())
    }

    fn routing_row<'a>(page: &'a MiscEditable, key: &str) -> Option<&'a MiscRow> {
        page.groups
            .iter()
            .flat_map(|group| &group.rows)
            .find(|row| row.key == key)
    }

    #[test]
    fn advanced_rows_are_listed_apart_whether_or_not_their_key_is_set() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        for (rows, key) in [
            (general_rows(), "poll.room_ms"),
            (general_rows(), "posture.tight_used"),
            (appearance_rows(), "graph.lens"),
            (performance_rows(), "auto.floor"),
        ] {
            assert!(keys(&rows).contains(&key), "{key}");
            assert!(!keys(&common(&rows)).contains(&key), "{key}");
        }
        assert_eq!(
            keys(&common(&performance_rows())),
            [
                "level",
                GPU_KEY,
                "custom.motion.animations",
                "custom.effects.shadows",
                "custom.terminal.scrollback",
                "custom.build.scratch"
            ]
        );

        // Routing: every row is there, each marked common or advanced.
        standard_room(dir.path())?;
        let page = read_routing_with(Some(dir.path()), None, &[])?;
        for key in ["weight", "limits.five_hour", "args", "conversation"] {
            let row = routing_row(&page, &format!("routing.codex.{key}")).unwrap();
            assert!(row.field.advanced && !row.resettable, "{key}");
        }
        assert!(
            !routing_row(&page, "routing.codex.enabled")
                .unwrap()
                .field
                .advanced
        );
        // The debug switch is listed without a theme file.
        let source = MiscSource {
            tab: MiscTab::Debug,
            room: None,
            theme: Some(dir.path().join("theme.toml")),
        };
        let Ok(MiscData::Editable(debug)) = source.read().data else {
            panic!("the debug tab did not read");
        };
        assert_eq!(debug.groups[0].rows.len(), 1);
        assert!(debug.groups[0].rows[0].field.advanced);

        // A value set in the file is the row's value.
        MiscAction {
            key: "routing.codex.weight".into(),
            value: Some(toml::Value::Integer(13)),
        }
        .run(&page, false)?;
        let page = read_routing_with(Some(dir.path()), None, &[])?;
        MiscAction {
            key: "routing.codex.tiers".into(),
            value: Some(vec!["heavy".to_owned()].into()),
        }
        .run(&page, false)?;
        let page = read_routing_with(Some(dir.path()), None, &[])?;
        let row = routing_row(&page, "routing.codex.weight").unwrap();
        assert!(row.field.advanced && row.editable && row.resettable);
        assert_eq!(row.value, "13");
        let tiers = routing_row(&page, "routing.codex.tiers").unwrap();
        assert!(tiers.field.advanced && tiers.editable);
        assert_eq!(tiers.value, "heavy");
        assert_eq!(tiers.marker, Some("(custom)"));
        Ok(())
    }

    #[test]
    fn switching_a_boolean_off_keeps_its_key_as_false_and_the_row() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        // General: the toggle sets false; the key is there and the row is listed.
        let path = dir.path().join("settings.json");
        let mut file = SettingsFile::load(&path)?;
        file.set("close.confirm_running", false.into())?;
        let file = SettingsFile::load(&path)?;
        assert_eq!(
            file.explicit("close.confirm_running"),
            Some(&serde_json::Value::Bool(false))
        );
        assert!(keys(&general_rows()).contains(&"close.confirm_running"));
        // Debug (advanced): on, then off through the same action the toggle runs.
        let theme = dir.path().join("theme.toml");
        std::fs::write(&theme, "[debug]\nfps_overlay = true\n")?;
        let source = MiscSource {
            tab: MiscTab::Debug,
            room: None,
            theme: Some(theme.clone()),
        };
        let Ok(MiscData::Editable(page)) = source.read().data else {
            panic!("the debug tab did not read");
        };
        MiscAction::from_text(
            MiscTab::Debug,
            "debug.fps_overlay",
            DEBUG_FIELDS[0],
            "false",
        )?
        .run(&page, false)?;
        let text = std::fs::read_to_string(&theme)?;
        assert!(text.contains("fps_overlay = false"), "{text}");
        let Ok(MiscData::Editable(page)) = source.read().data else {
            panic!("the debug tab did not read");
        };
        assert_eq!(page.groups[0].rows.len(), 1);
        assert_eq!(page.groups[0].rows[0].value, "false");
        // Reset removes the key; the row stays.
        MiscAction::from_text(MiscTab::Debug, "debug.fps_overlay", DEBUG_FIELDS[0], "")?
            .run(&page, false)?;
        assert!(!std::fs::read_to_string(&theme)?.contains("fps_overlay"));
        let Ok(MiscData::Editable(page)) = source.read().data else {
            panic!("the debug tab did not read");
        };
        assert_eq!(page.groups[0].rows.len(), 1);
        Ok(())
    }

    #[test]
    fn resetting_an_advanced_row_removes_its_key_and_keeps_the_row() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        // Routing: clearing removes the key.
        standard_room(dir.path())?;
        let set = |key: &str, value: toml::Value| -> anyhow::Result<()> {
            let page = read_routing_with(Some(dir.path()), None, &[])?;
            MiscAction {
                key: key.into(),
                value: Some(value),
            }
            .run(&page, false)
        };
        set("routing.codex.weight", toml::Value::Integer(13))?;
        set("routing.codex.args", vec!["--search".to_owned()].into())?;
        set("routing.codex.limits.weekly", toml::Value::Integer(40))?;
        set("routing.codex.models", vec!["gpt".to_owned()].into())?;
        set("routing.codex.session", "fresh".into())?;
        for key in ["weight", "args", "limits.weekly", "models", "session"] {
            let page = read_routing_with(Some(dir.path()), None, &[])?;
            let key = format!("routing.codex.{key}");
            let row = routing_row(&page, &key).unwrap();
            assert!(row.resettable, "{key}");
            let clear = MiscAction::from_text(MiscTab::Routing, &key, row.field, "")?;
            assert_eq!(clear.value, None);
            clear.run(&page, false)?;
            let page = read_routing_with(Some(dir.path()), None, &[])?;
            let row = routing_row(&page, &key).expect("the row stays");
            assert!(!row.resettable, "{key}");
            let table: toml::Table =
                toml::from_str(&std::fs::read_to_string(dir.path().join("routing.toml"))?)?;
            let value = key
                .strip_prefix("routing.codex.")
                .unwrap()
                .split('.')
                .try_fold(table.get("codex").unwrap(), |value, part| value.get(part));
            assert_eq!(value, None, "{key}");
        }
        let routing = route::Settings::load(dir.path())?;
        assert!(routing.models("codex").is_none());
        let policy = RoomPolicy::load(dir.path())?;
        assert_eq!(
            routing.call_sessions("codex", &policy).continuation,
            policy.sessions.continuation
        );
        Ok(())
    }

    #[test]
    fn the_advanced_agent_rows_write_settings_json() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("settings.json");
        let save = |key: &str, text: &str| -> anyhow::Result<()> {
            let page = read_routing_with(None, Some(&path), &[])?;
            let row = routing_row(&page, key).expect("the row");
            assert!(row.field.advanced && row.editable, "{key}");
            MiscAction::from_text(MiscTab::Routing, key, row.field, text)?.run(&page, false)
        };
        save("chairs.codex", "3")?;
        save("statusline.default_models.codex", "gpt")?;
        save("approvals.accounts.codex.quota-ask", "deny")?;
        let file = SettingsFile::load(&path)?;
        assert_eq!(file.settings().chairs.get("codex"), Some(&3));
        assert_eq!(
            file.explicit("statusline.default_models.codex"),
            Some(&serde_json::json!("gpt"))
        );
        assert_eq!(
            file.explicit("approvals.accounts.codex.quota-ask"),
            Some(&serde_json::json!("deny"))
        );
        // Ask, and an empty text, remove the key.
        save("approvals.accounts.codex.quota-ask", "ask")?;
        save("chairs.codex", "")?;
        let file = SettingsFile::load(&path)?;
        assert!(file.explicit("approvals.accounts.codex").is_none());
        assert!(file.explicit("chairs.codex").is_none());
        Ok(())
    }

    #[test]
    fn the_agent_icons_row_sets_every_agent_and_per_agent_styles_stay_possible()
    -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let theme = dir.path().join("theme.toml");
        std::fs::write(&theme, "# mine\n[icons]\nkimi = \"cli\"\n")?;
        let mut file = TomlFile::load(&theme)?;
        assert!(!icons_explicit(&file));
        write_icons(&mut file, Some("ai"), theme_check)?;
        let parsed = Theme::parse(file.text()).unwrap();
        for agent in ICON_AGENTS {
            assert_eq!(
                parsed.icons.get(agent).map(|style| style.key()),
                Some("ai"),
                "{agent}"
            );
        }
        assert_eq!(appearance_value(&parsed, ICONS_KEY), "ai");
        // Theme files keep their shape: the per-agent keys, the other keys and the comment stay.
        assert!(file.text().contains("# mine") && file.text().contains("kimi"));
        assert!(file.get("icons.claude2").is_some());
        assert!(icons_explicit(&file));
        // One agent can still differ in the file; the row then reads mixed.
        file.set("icons.claude2", "cli".into(), theme_check)?;
        let parsed = Theme::parse(file.text()).unwrap();
        assert_eq!(appearance_value(&parsed, ICONS_KEY), MIXED_ICONS);
        write_icons(&mut file, Some("cli"), theme_check)?;
        assert_eq!(
            appearance_value(&Theme::parse(file.text()).unwrap(), ICONS_KEY),
            "cli"
        );
        // Reset removes the agents' keys and leaves the rest.
        write_icons(&mut file, None, theme_check)?;
        assert!(!icons_explicit(&file));
        assert!(file.get("icons.kimi").is_some());
        assert!(write_icons(&mut file, Some("png"), theme_check).is_err());
        // Ten rows became one.
        assert!(APPEARANCE.iter().all(|row| !row.key.starts_with("icons.")));
        assert_eq!(
            APPEARANCE.iter().filter(|row| row.key == ICONS_KEY).count(),
            1
        );
        Ok(())
    }

    #[test]
    fn an_old_hardware_file_with_removed_or_advanced_keys_still_loads() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("hardware.toml");
        std::fs::write(
            &path,
            "level = \"medium\"\n[custom]\ngraph.label_limit = 42\ngraph.shadow_limit = 10\n\
             live.poll_scale = 1.25\nmemory.body_cache = 50\ngraph.curved_edge_limit = 7\n",
        )?;
        let config = hardware::load(&path);
        assert_eq!(config.level, hardware::HardwareLevel::Medium);
        assert_eq!(config.knobs.graph_label_limit, 42);
        assert_eq!(config.knobs.memory_body_cache, 50);
        assert_eq!(config.knobs.graph_curved_edge_limit, 7);
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
        Ok(())
    }

    #[test]
    fn the_default_row_counts_per_page() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        // General: 58 rows, 35 of them advanced (8 of those decimal); `render.gpu` lives on
        // Performance.
        assert_eq!(general_rows().len(), 58);
        assert_eq!(common(&general_rows()).len(), 23);
        // Appearance: the icons are one row; 3 rows are advanced.
        assert_eq!(APPEARANCE.len(), 19);
        assert_eq!(common(&appearance_rows()).len(), 16);
        // Performance: 12 hardware.toml rows, plus the Graphics card row (settings.json).
        assert_eq!(PERFORMANCE.len(), 12);
        assert_eq!(common(&performance_rows()).len(), 6);
        standard_room(dir.path())?;
        let room = RoomPage::read(dir.path(), false).map_err(|error| anyhow!(error))?;
        let page = read_routing_with(Some(dir.path()), None, &[])?;
        let before: usize = page
            .groups
            .iter()
            .map(|group| ABOVE_DEFAULT_FIELDS.len() + routing_fields(&group.name).count())
            .sum();
        let after: usize = page.groups.iter().map(|group| group.rows.len()).sum();
        // 63 with `merge.unanswered_review`, `merge.unanswered_after` and the three
        // `merge.auto_review` rows (#226), then 65 with the two wiki rows, 66 with
        // `merge.format` (#377), 69 with the wiki model and the note agent and model rows, 80
        // with the keys that had no row (#388).
        assert_eq!(room.rows.len(), 80);
        // Status line and finish notice settings that General shows are left out: seven of them.
        assert_eq!(room.shown_rows().count(), 73);
        let common_room = room
            .shown_rows()
            .filter(|(_, row)| !fields::is_advanced(&row.key))
            .count();
        assert_eq!(common_room, 16);
        // 236 = 8 accounts * (2 above_default rows + routing rows); each also has 6 rows of
        // settings.json.
        assert_eq!((before, after), (236, 284));
        for name in ["claude", "codex"] {
            let group = page.groups.iter().find(|group| group.name == name).unwrap();
            assert_eq!(routing_fields(name).count(), 28);
            assert_eq!(group.rows.len(), 36, "{name}");
            let common = group.rows.iter().filter(|row| !row.field.advanced).count();
            assert_eq!(common, 14, "{name}");
        }
        Ok(())
    }

    #[test]
    fn typed_values_parse_by_kind() {
        assert_eq!(
            Value::parse(RowKind::Whole, " 1500 "),
            Ok(Value::Whole(1500))
        );
        assert!(Value::parse(RowKind::Whole, "-1").is_err());
        assert!(Value::parse(RowKind::Decimal, "nan").is_err());
        assert_eq!(
            Value::parse(RowKind::List, "jobs, , leader"),
            Ok(Value::List(vec!["jobs".into(), "leader".into()]))
        );
        assert_eq!(
            Value::List(vec!["a".into()]).to_json(),
            serde_json::json!(["a"])
        );
        assert_eq!(Value::Whole(3).to_toml().as_integer(), Some(3));
    }

    #[test]
    fn changing_page_drops_the_edit_and_the_status() {
        let mut view = SettingsView::new();
        view.editing = Some(("poll.room_ms".into(), LineInput::new("1")));
        view.status = Some(Status::Saved("x"));
        view.switch_to = Some("mine".into());
        view.show(Page::General);
        assert!(view.editing.is_some());
        view.show(Page::Appearance);
        assert!(view.editing.is_none() && view.status.is_none());
        assert!(view.switch_to.is_none());
    }

    #[test]
    fn room_rows_follow_core_fields() {
        let chairs = find_row(Page::Room, "room.chairs").unwrap();
        assert_eq!(chairs.kind, RowKind::Whole);
        assert_eq!(chairs.label, "Chairs");
        assert!(find_row(Page::Room, "sandbox.home").unwrap().restart);
        assert!(!find_row(Page::Room, "calls.mode").unwrap().restart);
        assert!(find_row(Page::Room, SAVE_AS).is_none());
        let list = Value::parse(RowKind::List, "a, b").unwrap();
        assert_eq!(room_value(Some(&list.to_toml_value())), "a, b");
        assert_eq!(Value::Whole(3).to_toml_value(), toml::Value::Integer(3));
    }

    /// Runs `action` on the room as `page` read it.
    fn run(action: RoomAction, page: &RoomPage) -> anyhow::Result<()> {
        let current = page.profile.as_deref();
        action.run(&page.room, Some(page.seen.clone()), current)
    }

    /// Reruns one test with a private home and PATH without changing other tests' environment.
    fn isolated_profile_test(test: &str) -> bool {
        const CHILD: &str = "ROOMIA_SETTINGS_PROFILE_TEST";
        if env::var_os(CHILD).is_some() {
            return false;
        }
        let home = tempfile::tempdir().unwrap();
        let output = Command::new(env::current_exe().unwrap())
            .args(["--exact", test, "--nocapture"])
            .env_clear()
            .env(CHILD, "1")
            .env("HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path().join("config"))
            .env("XDG_CACHE_HOME", home.path().join("cache"))
            .env("XDG_STATE_HOME", home.path().join("state"))
            .env("XDG_DATA_HOME", home.path().join("data"))
            .env("PATH", home.path().join("bin"))
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout}\n{}",
            String::from_utf8_lossy(&output.stderr)
        );
        true
    }

    #[test]
    fn the_room_picker_shows_invalid_profiles_and_reports_the_reason() -> anyhow::Result<()> {
        if isolated_profile_test(
            "state::settings_view::tests::the_room_picker_shows_invalid_profiles_and_reports_the_reason",
        ) {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let profiles = profile::dir()?;
        fs::create_dir_all(&profiles)?;
        fs::write(profiles.join("broken.toml"), "[room\nchairs = 7\n")?;
        fs::write(profiles.join("ready.toml"), "[room]\nchairs = 7\n")?;

        let page = RoomPage::read(dir.path(), false).map_err(|error| anyhow!(error))?;
        let ready = page.profiles.iter().find(|p| p.name == "ready").unwrap();
        let broken = page.profiles.iter().find(|p| p.name == "broken").unwrap();
        assert!(ready.valid && ready.reason.is_none());
        assert!(!broken.valid);
        let reason = broken.reason.as_deref().unwrap();
        assert!(reason.contains("line 1, column"), "{reason}");

        let mut view = SettingsView::new();
        view.show(Page::Room);
        view.pick_profile(ready, false);
        assert_eq!(view.switch_to.as_deref(), Some("ready"));
        view.pick_profile(broken, false);
        assert_eq!(view.switch_to, None);
        assert_eq!(
            view.status,
            Some(Status::Problem(format!(
                "Profile broken is invalid: {reason}"
            )))
        );
        assert_eq!(fs::read_dir(dir.path())?.count(), 0);
        Ok(())
    }

    /// The fake agent CLIs are shell scripts.
    #[cfg(unix)]
    #[test]
    fn applying_a_profile_checks_agents_without_writing_status_cache() -> anyhow::Result<()> {
        if isolated_profile_test(
            "state::settings_view::tests::applying_a_profile_checks_agents_without_writing_status_cache",
        ) {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let room = dir.path();
        let standard = Profile::load(profile::STANDARD)?.render(room, |_| Ok(None))?;
        fs::write(room.join("room.toml"), standard.room)?;
        fs::write(room.join("routing.toml"), standard.routing)?;
        fs::write(room.join("sessions.json"), "{}")?;
        let page = RoomPage::read(room, false).map_err(|error| anyhow!(error))?;

        let profiles = profile::dir()?;
        fs::create_dir_all(&profiles)?;
        fs::write(
            profiles.join("next.toml"),
            "agents = [\"cursor\", \"codex\"]\n[room]\nchairs = 7\n",
        )?;
        let bin = PathBuf::from(env::var_os("PATH").unwrap());
        fs::create_dir(&bin)?;
        let cursor = bin.join(roomia_core::adapters::cursor::CLI);
        fs::write(&cursor, "#!/bin/sh\nexit 1\n")?;
        fs::set_permissions(&cursor, fs::Permissions::from_mode(0o755))?;
        let cache = PathBuf::from(env::var_os("XDG_CACHE_HOME").unwrap());

        let action = RoomAction::Apply("next".into());
        let error = run(action.clone(), &page).unwrap_err().to_string();
        assert!(
            error.contains("codex") && error.contains("not installed"),
            "{error}"
        );
        assert!(
            error.contains("cursor") && error.contains("not logged in"),
            "{error}"
        );
        assert_eq!(Seen::read(room)?, page.seen);
        assert_eq!(fs::read_dir(room)?.count(), 3);
        assert!(!cache.exists());

        let codex = bin.join("codex");
        fs::write(&codex, "#!/bin/sh\nexit 0\n")?;
        fs::set_permissions(codex, fs::Permissions::from_mode(0o755))?;
        fs::write(&cursor, "#!/bin/sh\n[ \"$1\" = status ]\n")?;
        run(action, &page)?;
        let applied = RoomPage::read(room, false).map_err(|error| anyhow!(error))?;
        assert_eq!(applied.profile.as_deref(), Some("next"));
        assert!(!applied.differs());
        assert!(!cache.exists());
        Ok(())
    }

    #[test]
    fn the_room_page_marks_a_changed_setting_and_writes_through_core() {
        if isolated_profile_test(
            "state::settings_view::tests::the_room_page_marks_a_changed_setting_and_writes_through_core",
        ) {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let room = dir.path();
        let standard = Profile::load(profile::STANDARD).unwrap();
        let rendered = standard.render(room, |_| Ok(None)).unwrap();
        std::fs::write(room.join("room.toml"), &rendered.room).unwrap();
        std::fs::write(room.join("routing.toml"), &rendered.routing).unwrap();
        assert_eq!(room_folder(room), room);
        let page = RoomPage::read(room, false).unwrap();
        assert_eq!(page.profile.as_deref(), Some("standard"));
        assert_eq!(page.label, "profile standard");
        assert!(!page.differs());

        let chairs = RoomAction::Set("room.chairs", toml::Value::Integer(7));
        run(chairs, &page).unwrap();
        // A second change from the same read is refused: room.toml changed since.
        let mode = RoomAction::Set("calls.mode", "background".into());
        let error = run(mode, &page).unwrap_err();
        assert!(custom::changed_on_disk(&error), "{error:#}");

        let page = RoomPage::read(room, true).unwrap();
        assert_eq!(page.label, "profile standard (custom)");
        let row = page.rows.iter().find(|row| row.key == "room.chairs");
        let row = row.unwrap();
        assert_eq!(marker(row), Some("(custom)"));
        assert_eq!(row.value, Some(toml::Value::Integer(7)));
        assert_eq!(row.profile_default, None);
        assert!(room.join(custom::FILE).is_file());
        assert!(page.last_change["room.chairs"].contains("user (app)"));

        run(RoomAction::Reset("room.chairs".into()), &page).unwrap();
        let page = RoomPage::read(room, true).unwrap();
        assert!(!page.differs());
        assert!(!room.join(custom::FILE).exists());
    }

    #[test]
    fn enter_while_a_save_runs_keeps_the_edit() {
        let mut view = SettingsView::new();
        view.editing = Some(("max_chairs".into(), LineInput::new("7")));
        view.busy = true;
        assert_eq!(view.submit(), None);
        assert_eq!(
            view.editing,
            Some(("max_chairs".into(), LineInput::new("7")))
        );
        view.busy = false;
        assert_eq!(view.submit().as_deref(), Some("7"));
        assert_eq!(view.editing, None);
    }

    #[test]
    fn the_performance_page_lists_level_and_the_custom_knobs() {
        let level = find_row(Page::Performance, "level").unwrap();
        assert_eq!(level.kind, RowKind::Choice(settings::LEVELS));
        let keys: Vec<&str> = PERFORMANCE.iter().map(|row| row.key).collect();
        for key in [
            "custom.graph.label_limit",
            "custom.graph.shadow_limit",
            "custom.motion.animations",
            "custom.effects.shadows",
            "custom.live.poll_scale",
            "custom.terminal.scrollback",
            "custom.memory.body_cache",
        ] {
            assert!(keys.contains(&key), "{key} missing from {keys:?}");
        }
        assert_eq!(
            find_row(Page::Performance, "custom.live.poll_scale")
                .unwrap()
                .kind,
            RowKind::Decimal
        );
        assert_eq!(
            find_row(Page::Performance, "custom.effects.shadows")
                .unwrap()
                .kind,
            RowKind::Choice(&["flat", "soft", "full"])
        );
    }

    #[test]
    fn the_performance_page_carries_the_graphics_card_row() {
        let rows = performance_rows();
        let gpu = rows
            .iter()
            .copied()
            .find(|row| row.key == GPU_KEY)
            .expect("the Graphics card row");
        assert_eq!(gpu.label, "Graphics card");
        assert_eq!(
            gpu.kind,
            RowKind::Choice(&["auto", "integrated", "discrete"])
        );
        // The help says it applies after restart.
        assert!(gpu.restart);
        // It sits right after the hardware level, before the `[custom]` knobs.
        assert_eq!(
            keys(&common(&rows)),
            [
                "level",
                GPU_KEY,
                "custom.motion.animations",
                "custom.effects.shadows",
                "custom.terminal.scrollback",
                "custom.build.scratch"
            ]
        );
        // The General page does not list it: the Performance page owns it.
        assert!(general_rows().iter().all(|row| row.key != GPU_KEY));
        assert!(find_row(Page::Performance, GPU_KEY).is_some());
    }

    #[test]
    fn the_graphics_card_row_writes_a_choice_and_rejects_an_unknown_one() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("settings.json");
        let file = SettingsFile::load(&path)?;
        // The default applies until the file names the key.
        assert_eq!(gpu_value(file.settings()), "auto");
        assert!(file.explicit(GPU_KEY).is_none());

        // The dropdown writes one of the row's words through the settings file.
        let gpu = performance_rows()
            .into_iter()
            .find(|row| row.key == GPU_KEY)
            .unwrap();
        let value = Value::parse(gpu.kind, "discrete").unwrap();
        let mut file = SettingsFile::load(&path)?;
        file.set(GPU_KEY, value.to_json())?;
        let file = SettingsFile::load(&path)?;
        assert_eq!(gpu_value(file.settings()), "discrete");
        assert_eq!(file.explicit(GPU_KEY), Some(&serde_json::json!("discrete")));

        // An unknown word is refused by the write path, and nothing changes.
        let unknown = Value::parse(gpu.kind, "fastest").unwrap();
        let mut file = SettingsFile::load(&path)?;
        assert!(file.set(GPU_KEY, unknown.to_json()).is_err());
        let file = SettingsFile::load(&path)?;
        assert_eq!(gpu_value(file.settings()), "discrete");

        // Reset removes the key, so the default applies again.
        let mut file = SettingsFile::load(&path)?;
        file.unset(GPU_KEY)?;
        assert_eq!(gpu_value(SettingsFile::load(&path)?.settings()), "auto");
        Ok(())
    }

    #[test]
    fn the_graphics_card_row_offers_three_choices_and_keeps_an_unknown_value() -> anyhow::Result<()>
    {
        // The Graphics card sub-tab of the Performance tab owns the row.
        assert_eq!(SubTab::Hardware.tab(), Tab::Performance);
        assert_eq!(SubTab::Hardware.page(), Page::Performance);
        let gpu = gpu_row();
        assert_eq!(gpu.key, GPU_KEY);
        let choices = row_choices(&gpu);
        assert_eq!(
            choices
                .iter()
                .map(|choice| choice.value.as_str())
                .collect::<Vec<_>>(),
            ["auto", "integrated", "discrete"]
        );
        assert_eq!(row_control(&gpu), Control::DropdownOther);

        // A stored word the list does not know still loads, and the dropdown shows it as Other
        // with its text kept, not dropped.
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"render": {"gpu": "fastest"}}"#)?;
        let file = SettingsFile::load(&path)?;
        let value = gpu_value(file.settings());
        assert_eq!(value, "fastest");
        let state = crate::state::settings_controls::DropdownOtherState::new(&value, &choices);
        assert!(state.is_other());
        assert_eq!(state.value(), "fastest");
        Ok(())
    }

    #[test]
    fn performance_values_come_from_the_config_in_use() {
        let config = hardware::parse("level = \"light\"\n[custom]\ngraph.label_limit = 42\n");
        assert_eq!(performance_value(&config, "level"), "light");
        assert_eq!(performance_value(&config, "custom.graph.label_limit"), "42");
        assert_eq!(performance_value(&config, "custom.graph.shadow_limit"), "0");
        assert_eq!(
            performance_value(&config, "custom.motion.animations"),
            "false"
        );
        assert_eq!(performance_value(&config, "custom.effects.shadows"), "flat");
        assert_eq!(performance_value(&config, "custom.live.poll_scale"), "2");
        assert_eq!(
            performance_value(&config, "custom.terminal.scrollback"),
            "2000"
        );
        assert_eq!(
            performance_value(&config, "custom.memory.body_cache"),
            "100"
        );
        assert_eq!(
            performance_value(&hardware::HardwareConfig::default(), "level"),
            "auto"
        );
    }

    /// The same TomlFile edits the view's save makes: `level` top-level, the rest under
    /// `[custom]`.
    #[test]
    fn a_performance_edit_saves_into_hardware_toml_and_reset_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hardware.toml");
        let check = |text: &str| {
            toml::from_str::<toml::Table>(text)
                .map(|_| ())
                .map_err(|error| error.to_string())
        };
        let mut file = settings::TomlFile::load(&path).unwrap();
        file.set("custom.graph.label_limit", 42i64.into(), check)
            .unwrap();
        file.set("level", "medium".into(), check).unwrap();
        let config = hardware::load(&path);
        assert_eq!(config.level, hardware::HardwareLevel::Medium);
        assert_eq!(config.knobs.graph_label_limit, 42);
        assert!(config.pinned.contains("graph.label_limit"));
        assert!(config.warnings.is_empty(), "{:?}", config.warnings);
        assert!(file.get("custom.graph.label_limit").is_some());

        file.unset("custom.graph.label_limit", check).unwrap();
        let config = hardware::load(&path);
        assert_eq!(config.knobs.graph_label_limit, 150);
        assert!(!config.pinned.contains("graph.label_limit"));
        assert!(file.get("custom.graph.label_limit").is_none());
    }

    #[test]
    fn a_bad_hardware_file_warns_and_the_page_still_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("hardware.toml");
        std::fs::write(&path, "level = \"high\"\nlevel = \"max\"\n").unwrap();
        let config = hardware::load(&path);
        assert!(!config.warnings.is_empty(), "{:?}", config.warnings);
        // A syntax error falls back to the defaults; nothing fails.
        let expected = hardware::HardwareConfig {
            warnings: config.warnings.clone(),
            ..hardware::HardwareConfig::default()
        };
        assert_eq!(config, expected);
        assert_eq!(performance_value(&config, "level"), "auto");
        // A bad value warns on its key and keeps the default.
        std::fs::write(&path, "[custom]\ngraph.label_limit = \"many\"\n").unwrap();
        let config = hardware::load(&path);
        assert!(
            config
                .warnings
                .iter()
                .any(|w| w.contains("graph.label_limit")),
            "{:?}",
            config.warnings
        );
        assert_eq!(
            performance_value(&config, "custom.graph.label_limit"),
            "300"
        );
    }

    fn role_edit(key: &str, value: &str) -> PendingEdit {
        PendingEdit::Routing(MiscAction {
            key: key.into(),
            value: Some(value.into()),
        })
    }

    #[test]
    fn only_role_rows_and_the_senior_switch_ask() {
        for field in ["role", "default_role", "max_role", "roles"] {
            let edit = role_edit(&format!("routing.codex.{field}"), "senior");
            assert_eq!(
                edit.senior_scope(),
                Some(SeniorScope::Agent("codex".into()))
            );
        }
        assert_eq!(role_edit("routing.codex.weight", "3").senior_scope(), None);
        assert_eq!(
            role_edit("routing.codex.sandbox", "off").senior_scope(),
            None
        );
        let switch = |on: bool| PendingEdit::Room(RoomAction::Set(roles::SENIOR_SWITCH, on.into()));
        assert_eq!(switch(true).senior_scope(), Some(SeniorScope::AllAgents));
        assert_eq!(switch(false).senior_scope(), None);
        let chairs = PendingEdit::Room(RoomAction::Set("room.chairs", 7.into()));
        assert_eq!(chairs.senior_scope(), None);
        assert_eq!(PendingEdit::Room(RoomAction::ResetAll).senior_scope(), None);
    }

    #[test]
    fn the_proposed_routing_has_the_edit_and_leaves_the_file_alone() -> anyhow::Result<()> {
        let text = "[codex]\nweight = 2\n";
        let with = routing_with(text, "codex", "role", Some(&"senior".into()))?;
        let table: toml::Table = toml::from_str(&with)?;
        assert_eq!(table["codex"]["role"].as_str(), Some("senior"));
        assert_eq!(table["codex"]["weight"].as_integer(), Some(2));
        let without = routing_with(&with, "codex", "role", None)?;
        assert!(!without.contains("role"));
        Ok(())
    }

    fn senior_room() -> anyhow::Result<tempfile::TempDir> {
        let dir = tempfile::tempdir()?;
        let profile = Profile::load(profile::STANDARD)?;
        let rendered = profile.render(dir.path(), |_| Ok(None))?;
        fs::write(dir.path().join("room.toml"), rendered.room)?;
        fs::write(dir.path().join("routing.toml"), rendered.routing)?;
        Ok(dir)
    }

    #[test]
    fn cancel_saves_nothing() -> anyhow::Result<()> {
        let dir = senior_room()?;
        let before = Seen::read(dir.path())?;
        let mut prompt = SeniorPrompt::new(
            role_edit("routing.codex.role", "senior"),
            vec!["codex".into()],
            Some(before.clone()),
        );
        prompt
            .dialog
            .choose(SeniorWithoutSandbox::ContinueWithoutSandbox);
        assert!(prompt.dialog.needs_second_confirmation());
        prompt.dialog.confirm_second(false);
        let Step::Done(outcome) = prompt.dialog.step else {
            panic!("the dialog decided");
        };
        assert_eq!(outcome, Outcome::Cancelled);
        run_senior(dir.path(), Some(before.clone()), &prompt, outcome)?;
        assert_eq!(Seen::read(dir.path())?, before);
        Ok(())
    }

    #[test]
    fn turning_the_sandbox_on_saves_it_with_the_role() -> anyhow::Result<()> {
        let dir = senior_room()?;
        let seen = Seen::read(dir.path())?;
        let prompt = SeniorPrompt::new(
            role_edit("routing.codex.role", "senior"),
            vec!["codex".into()],
            Some(seen.clone()),
        );
        run_senior(dir.path(), Some(seen), &prompt, Outcome::SeniorWithSandbox)?;
        let saved: toml::Table = toml::from_str(Seen::read(dir.path())?.routing_text())?;
        assert_eq!(saved["codex"]["sandbox"].as_str(), Some("required"));
        assert_eq!(saved["codex"]["role"].as_str(), Some("senior"));
        Ok(())
    }

    #[test]
    fn a_stale_edit_is_refused_before_anything_is_written() -> anyhow::Result<()> {
        let dir = senior_room()?;
        let seen = Seen::read(dir.path())?;
        let mut text = fs::read_to_string(dir.path().join("routing.toml"))?;
        text.push_str("\n# edited outside\n");
        fs::write(dir.path().join("routing.toml"), &text)?;
        let prompt = SeniorPrompt::new(
            role_edit("routing.codex.role", "senior"),
            vec!["codex".into()],
            Some(seen.clone()),
        );
        let error =
            run_senior(dir.path(), Some(seen), &prompt, Outcome::SeniorWithSandbox).unwrap_err();
        assert!(custom::changed_on_disk(&error), "{error:#}");
        assert_eq!(fs::read_to_string(dir.path().join("routing.toml"))?, text);
        Ok(())
    }

    #[test]
    fn routing_role_dropdown_options_and_saved_key() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        standard_room(dir.path())?;
        let page = read_routing_with(Some(dir.path()), None, &[])?;

        let codex = routing_row(&page, "routing.codex.role").expect("codex role row");
        assert_eq!(codex.field.label, "Highest role without approval");
        let codex_menu = codex.role.as_ref().expect("codex role dropdown");
        assert_eq!(
            codex_menu.choices().collect::<Vec<_>>(),
            [
                ("Intern", "intern"),
                ("Junior (default)", "junior"),
                ("Senior", "senior"),
            ]
        );
        assert_eq!(codex_menu.current_value(), "junior");

        let agy = routing_row(&page, "routing.agy.role").expect("agy role row");
        let agy_menu = agy.role.as_ref().expect("agy role dropdown");
        assert_eq!(
            agy_menu.choices().collect::<Vec<_>>(),
            [("Intern (default)", "intern"), ("Senior", "senior")]
        );
        assert!(
            agy_menu
                .row
                .restrictions
                .iter()
                .any(|line| line.starts_with("Cannot run as junior"))
        );

        // An older file's `roles` would outrank the picked role, so the save drops the old keys.
        let routing = dir.path().join("routing.toml");
        let mut old: toml::Table = toml::from_str(&fs::read_to_string(&routing)?)?;
        let table = old
            .entry("codex")
            .or_insert_with(|| toml::Value::Table(Default::default()))
            .as_table_mut()
            .unwrap();
        table.insert("roles".into(), toml::Value::Array(vec!["senior".into()]));
        table.insert("lock_role".into(), true.into());
        fs::write(&routing, toml::to_string(&old)?)?;
        let page = read_routing_with(Some(dir.path()), None, &[])?;
        let codex = routing_row(&page, "routing.codex.role").expect("codex role row");

        // Picking a role writes the existing `routing.<agent>.role` key in routing.toml.
        let save_intern = MiscAction {
            key: codex.key.clone(),
            value: Some("intern".into()),
        };
        save_intern.run(&page, false)?;
        let saved: toml::Table =
            toml::from_str(&fs::read_to_string(dir.path().join("routing.toml"))?)?;
        assert_eq!(saved["codex"]["role"].as_str(), Some("intern"));
        assert!(saved["codex"].get("roles").is_none());
        assert!(saved["codex"].get("lock_role").is_none());

        let reread = read_routing_with(Some(dir.path()), None, &[])?;
        let codex_after = routing_row(&reread, "routing.codex.role").unwrap();
        let after_menu = codex_after.role.as_ref().unwrap();
        assert_eq!(after_menu.current_value(), "intern");
        assert_eq!(after_menu.shown_label(), "Intern");

        // Picking senior still enters the senior-without-sandbox gate for that agent.
        let pick_senior = PendingEdit::Routing(MiscAction {
            key: codex.key.clone(),
            value: Some("senior".into()),
        });
        assert_eq!(
            pick_senior.senior_scope(),
            Some(SeniorScope::Agent("codex".into()))
        );
        Ok(())
    }

    #[test]
    fn a_chooser_names_the_default_of_an_unset_value() {
        let known = Known {
            agents: vec![("codex".into(), "codex".into())],
            models: BTreeMap::from([("codex".into(), vec![("m".into(), "Model".into())])]),
            ..Known::default()
        };
        let values = |key: &str, agent: &str| -> Vec<String> {
            let choices = chooser(&known, key, agent, "").unwrap();
            choices.into_iter().map(|choice| choice.value).collect()
        };
        assert_eq!(values("startup.room", ""), ["none", "last"]);
        assert_eq!(values("vault.wiki_agent", ""), ["", "codex"]);
        assert_eq!(values("vault.wiki_model", "codex"), ["", "m"]);
        assert_eq!(values("vault.wiki_model", ""), [""]);
        assert!(!is_chooser("calls.notes_path"));
        let leader = chooser(&known, "posture.leader", "", "claude2").unwrap();
        assert_eq!(leader[0].label, "Default: claude2 (General)");
        // A fixed-words row that is unset gets an entry too, instead of an empty Other.
        let row = Row {
            default: "inherited",
            ..mapped_row(RowKind::Choice(&["off"]))
        };
        let choices = with_unset(&row, "", row_choices(&row));
        assert_eq!(choices[0].label, "Default: inherited");
        assert_eq!(with_unset(&row, "off", row_choices(&row)).len(), 1);
    }

    #[test]
    fn the_default_entry_of_a_room_chooser_removes_the_key() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        standard_room(dir.path())?;
        let read = || RoomPage::read(dir.path(), false).map_err(|error| anyhow!(error));
        run(
            RoomAction::Set("vault.wiki_agent", "codex".into()),
            &read()?,
        )?;
        assert!(
            fs::read_to_string(dir.path().join("room.toml"))?.contains("wiki_agent = \"codex\"")
        );
        run(RoomAction::Set("vault.wiki_agent", "".into()), &read()?)?;
        assert!(!fs::read_to_string(dir.path().join("room.toml"))?.contains("wiki_agent = "));
        Ok(())
    }

    #[test]
    fn routing_summary_reads_common_and_advanced_fields() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        standard_room(dir.path())?;
        let page = read_routing_with(Some(dir.path()), None, &[])?;
        let codex = page
            .groups
            .iter()
            .find(|group| group.name == "codex")
            .unwrap();
        let common = RoutingSummary::from_group(codex, false);
        assert_eq!(common.enabled, Some(true));
        assert_eq!(common.role.as_deref(), Some("Junior (default)"));
        assert_eq!(common.sandbox.as_deref(), Some("inherited"));
        assert_eq!(common.custom_count, 0);

        let advanced = RoutingSummary::from_group(codex, true);
        assert!(advanced.enabled.is_none());
        assert!(
            advanced
                .details
                .iter()
                .any(|item| item.starts_with("weight:"))
        );
        Ok(())
    }

    #[test]
    fn room_advanced_groups_into_sections_and_filters() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        standard_room(dir.path())?;
        let page = RoomPage::read(dir.path(), false).map_err(|error| anyhow!(error))?;
        let all_sections = group_room_advanced(&page, "");
        assert!(all_sections.len() >= 10, "sections: {}", all_sections.len());
        let grouped_count: usize = all_sections.iter().map(|s| s.rows.len()).sum();
        let expected_count = page
            .shown_rows()
            .filter(|(_, row)| fields::is_advanced(&row.key))
            .count();
        assert_eq!(grouped_count, expected_count);

        let filtered = group_room_advanced(&page, "sandbox");
        assert!(!filtered.is_empty());
        assert!(filtered.iter().all(|s| !s.rows.is_empty()));
        assert!(filtered.iter().any(|s| s.id == "sandbox"));
        assert!(group_room_advanced(&page, "zzz-no-such-setting-xyz").is_empty());
        Ok(())
    }
}
