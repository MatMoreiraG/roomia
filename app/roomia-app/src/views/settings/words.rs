use roomia_i18n::t;

pub fn window_title() -> &'static str {
    t("settings_window.window_title", "Settings")
}
pub fn not_saved(error: &str) -> String {
    t("settings_window.not_saved", "Not saved: {error}").replace("{error}", error)
}
pub fn sandbox_for_senior_agents() -> &'static str {
    t(
        "settings_window.sandbox_for_senior_agents",
        "Sandbox for senior agents",
    )
}
pub fn no_cancel() -> &'static str {
    t("settings_window.no_cancel", "No, cancel")
}
pub fn yes_continue_without_sandbox() -> &'static str {
    t(
        "settings_window.yes_continue_without_sandbox",
        "Yes, continue without sandbox",
    )
}
pub fn senior_confirm_body(agents: &str) -> String {
    t(
        "settings_window.senior_confirm_body",
        "Are you sure? {agents} will run commands on your computer with no sandbox until you turn the sandbox on.",
    )
    .replace("{agents}", agents)
}
pub fn turn_sandbox_on() -> &'static str {
    t(
        "settings_window.turn_sandbox_on",
        "Turn the sandbox on and continue",
    )
}
pub fn continue_without_sandbox() -> &'static str {
    t(
        "settings_window.continue_without_sandbox",
        "Continue without sandbox",
    )
}
pub fn cancel() -> &'static str {
    t("settings_window.cancel", "Cancel")
}
pub fn agents_list(agents: &str) -> String {
    t("settings_window.agents_list", "Agents: {agents}").replace("{agents}", agents)
}
pub fn accounts() -> &'static str {
    t("settings_window.accounts", "Accounts")
}
pub fn check_for_updates() -> &'static str {
    t("settings_window.check_for_updates", "Check for updates")
}
pub fn update() -> &'static str {
    t("settings_window.update", "Update")
}
pub fn checking() -> &'static str {
    t("settings_window.checking", "Checking...")
}
pub fn no_trusted_workspaces() -> &'static str {
    t(
        "settings_window.no_trusted_workspaces",
        "No trusted workspaces.",
    )
}
pub fn reading() -> &'static str {
    t("settings_window.reading", "Reading…")
}
pub fn locked_roles(roles: &str) -> String {
    t("settings_window.locked_roles", "Locked roles: {roles}").replace("{roles}", roles)
}
pub fn sandbox_required() -> &'static str {
    t("settings_window.sandbox_required", "Sandbox: required")
}
pub fn budget_ask_percent(ask: &str) -> String {
    t("settings_window.budget_ask_percent", " · ask {ask}%").replace("{ask}", ask)
}
pub fn default() -> &'static str {
    t("settings_window.default", "default")
}
pub fn custom_overrides() -> &'static str {
    t("settings_window.custom_overrides", "Custom overrides")
}
pub fn no_room_selected() -> &'static str {
    t(
        "settings_window.no_room_selected",
        "no room selected in the main window",
    )
}
pub fn no_config_folder_env() -> &'static str {
    t(
        "settings_window.no_config_folder_env",
        "no config folder (HOME or XDG_CONFIG_HOME is not set)",
    )
}
pub fn saved(label: &str) -> String {
    t("settings_window.saved", "Saved: {label}.").replace("{label}", label)
}
pub fn read_again() -> &'static str {
    t("settings_window.read_again", "Read again from disk.")
}
pub fn file_changed_on_disk() -> &'static str {
    t(
        "settings_window.file_changed_on_disk",
        "The file changed on disk since it was read.",
    )
}
pub fn room_files_changed_on_disk() -> &'static str {
    t(
        "settings_window.room_files_changed_on_disk",
        "The room's files changed on disk since they were read.",
    )
}
pub fn settings_changed_on_disk() -> &'static str {
    t(
        "settings_window.settings_changed_on_disk",
        "The settings changed on disk since they were read.",
    )
}
pub fn kept_as_written(keys: &str) -> String {
    t(
        "settings_window.kept_as_written",
        "Kept as written, not read: {keys}.",
    )
    .replace("{keys}", keys)
}
pub fn no_file_yet() -> &'static str {
    t(
        "settings_window.no_file_yet",
        "No file yet: the first save creates it.",
    )
}
pub fn open_in_editor() -> &'static str {
    t("settings_window.open_in_editor", "Open in editor")
}
pub fn reload() -> &'static str {
    t("settings_window.reload", "Reload")
}
pub fn keep_mine() -> &'static str {
    t("settings_window.keep_mine", "Keep mine")
}
pub fn not_applied(problem: &str) -> String {
    t(
        "settings_window.not_applied",
        "Not applied, the last good settings stay: {problem}",
    )
    .replace("{problem}", problem)
}
pub fn theme_overridden() -> &'static str {
    t(
        "settings_window.theme_overridden",
        "The app is using the theme passed with --theme.",
    )
}
pub fn applies_after_restart() -> &'static str {
    t(
        "settings_window.applies_after_restart",
        "applies after restart",
    )
}
pub fn reset() -> &'static str {
    t("settings_window.reset", "Reset")
}
pub fn room_pick_title() -> &'static str {
    t("settings_window.room_pick_title", "Choose a room")
}
pub fn room_pick_hint() -> &'static str {
    t(
        "settings_window.room_pick_hint",
        "Picking a room selects it in the main window too.",
    )
}
pub fn room_pick_empty() -> &'static str {
    t(
        "settings_window.room_pick_empty",
        "No rooms to pick from yet. Create one in the main window or with roomia init, then choose it here.",
    )
}
pub fn reading_room() -> &'static str {
    t("settings_window.reading_room", "Reading the room…")
}
pub fn no_profile() -> &'static str {
    t("settings_window.no_profile", "no profile")
}
pub fn reset_all() -> &'static str {
    t("settings_window.reset_all", "Reset all")
}
pub fn save_as_profile_ellipsis() -> &'static str {
    t(
        "settings_window.save_as_profile_ellipsis",
        "Save as profile…",
    )
}
pub fn profile_invalid(name: &str) -> String {
    t("settings_window.profile_invalid", "{name} (invalid)").replace("{name}", name)
}
pub fn switch_move_profile(current: &str, name: &str) -> String {
    t(
        "settings_window.switch_move_profile",
        "Move this room from profile {current} to {name}?",
    )
    .replace("{current}", current)
    .replace("{name}", name)
}
pub fn switch_put_profile(name: &str) -> String {
    t(
        "settings_window.switch_put_profile",
        "Put this room on profile {name}?",
    )
    .replace("{name}", name)
}
pub fn keep_room_values() -> &'static str {
    t(
        "settings_window.keep_room_values",
        "Keep this room's values",
    )
}
pub fn apply_profile(name: &str) -> String {
    t("settings_window.apply_profile", "Apply profile {name}").replace("{name}", name)
}
pub fn switch_help() -> &'static str {
    t(
        "settings_window.switch_help",
        "Keep: the room's settings stay as they are, and those that differ from the new profile show as custom. Apply: every setting takes the new profile's value.",
    )
}
pub fn no_profile_to_compare() -> &'static str {
    t(
        "settings_window.no_profile_to_compare",
        "No profile to compare with.",
    )
}
pub fn profile_does_not_set(name: &str) -> String {
    t(
        "settings_window.profile_does_not_set",
        "Profile {name} does not set it.",
    )
    .replace("{name}", name)
}
pub fn profile_empty(name: &str) -> String {
    t("settings_window.profile_empty", "Profile {name}: (empty)").replace("{name}", name)
}
pub fn profile_value(name: &str, text: &str) -> String {
    t("settings_window.profile_value", "Profile {name}: {text}")
        .replace("{name}", name)
        .replace("{text}", text)
}
pub fn last_change(change: &str) -> String {
    t("settings_window.last_change", "Last change: {change}").replace("{change}", change)
}
pub fn empty() -> &'static str {
    t("settings_window.empty", "(empty)")
}
pub fn no_config_folder_settings() -> &'static str {
    t(
        "settings_window.no_config_folder_settings",
        "No config folder to save settings in.",
    )
}
pub fn no_config_folder_theme() -> &'static str {
    t(
        "settings_window.no_config_folder_theme",
        "No config folder to save the theme in.",
    )
}
pub fn agent_icons_invalid() -> &'static str {
    t(
        "settings_window.agent_icons_invalid",
        "Agent icons must be one of cli, ai.",
    )
}
pub fn no_config_folder_hardware() -> &'static str {
    t(
        "settings_window.no_config_folder_hardware",
        "No config folder to save hardware.toml in.",
    )
}
pub fn routing_col_agent() -> &'static str {
    t("settings_window.routing_col_agent", "Agent")
}
pub fn routing_col_status() -> &'static str {
    t("settings_window.routing_col_status", "Status")
}
pub fn routing_col_role() -> &'static str {
    t("settings_window.routing_col_role", "Role")
}
pub fn routing_col_sandbox() -> &'static str {
    t("settings_window.routing_col_sandbox", "Sandbox")
}
pub fn routing_col_details() -> &'static str {
    t("settings_window.routing_col_details", "Overrides")
}
pub fn routing_enabled() -> &'static str {
    t("settings_window.routing_enabled", "Enabled")
}
pub fn routing_disabled() -> &'static str {
    t("settings_window.routing_disabled", "Disabled")
}
pub fn routing_custom_count(count: usize) -> String {
    t("settings_window.routing_custom_count", "{count} custom")
        .replace("{count}", &count.to_string())
}
pub fn filter_placeholder() -> &'static str {
    t("settings_window.filter_placeholder", "Filter settings…")
}
pub fn filter_no_match() -> &'static str {
    t(
        "settings_window.filter_no_match",
        "No settings match this filter.",
    )
}
pub fn remove() -> &'static str {
    t("settings_window.remove", "Remove")
}
pub fn untrust_title() -> &'static str {
    t(
        "settings_window.untrust_title",
        "Remove trust for this folder?",
    )
}
pub fn untrust_body() -> &'static str {
    t(
        "settings_window.untrust_body",
        "Room settings, extra CLI arguments and verification commands for this folder will be ignored until you trust it again with roomia trust.",
    )
}
pub fn untrust_confirm() -> &'static str {
    t("settings_window.untrust_confirm", "Remove trust")
}
pub fn untrust_done(path: &str) -> String {
    t("settings_window.untrust_done", "removed trust for {path}").replace("{path}", path)
}
pub fn untrust_failed(error: &str) -> String {
    t(
        "settings_window.untrust_failed",
        "Could not remove trust: {error}",
    )
    .replace("{error}", error)
}
