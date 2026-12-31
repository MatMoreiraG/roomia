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
        roomia_core::stage::Stage::Prototype => t("settings.about.stage.prototype", stage.label()),
        roomia_core::stage::Stage::Alpha => t("settings.about.stage.alpha", stage.label()),
        roomia_core::stage::Stage::Beta => t("settings.about.stage.beta", stage.label()),
        roomia_core::stage::Stage::Full => t("settings.about.stage.full", stage.label()),
    }
}
pub fn about_version(version: &str) -> String {
    format!("{} {version}", app_name())
}
pub fn about_version_meaning(version: &str) -> String {
    t(
        "settings.about.version_meaning",
        "{version} is the version number of the program itself.",
    )
    .replace("{version}", version)
}
pub fn about_release_tag_meaning() -> &'static str {
    t(
        "settings.about.release_tag_meaning",
        "Release tags, such as p3.11.0, name published releases. They are numbered separately from the program version: p, then product area, milestone and fix.",
    )
}
pub fn about_build_release_tag(tag: &str) -> String {
    t(
        "settings.about.build_release_tag",
        "Latest release tag in this build: {tag}",
    )
    .replace("{tag}", tag)
}
