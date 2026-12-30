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
pub fn more_models(count: usize) -> String {
    t("settings_view.more_models", "{count} more").replace("{count}", &count.to_string())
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
        "Default: the highest-weight agent of another provider",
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
