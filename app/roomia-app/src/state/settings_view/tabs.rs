use super::*;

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
