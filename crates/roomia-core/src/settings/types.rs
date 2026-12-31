use super::*;

/// Every general setting, with its default when the file does not set it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// Interface language code (for example `"en"` or `"pt-BR"`). Defaults to `"en"` so it matches
    /// the `Kind::Choice(roomia_i18n::CODES)` validation; empty or unknown codes also fall back to
    /// English when passed to `roomia_i18n::select`.
    pub language: String,
    pub startup: Startup,
    /// A filename in the app's themes folder. Empty selects the default theme file.
    pub theme_file: String,
    /// The roomia binary for leader starts, quota refresh and job cancel. Empty: next to the app,
    /// then `PATH`.
    pub roomia_binary: String,
    pub sidebar: Sidebar,
    pub poll: Poll,
    pub quota: Quota,
    pub jobs: Jobs,
    pub close: Close,
    pub leader: Leader,
    pub switch: Switch,
    pub terminal: Terminal,
    pub render: Render,
    pub editor: Editor,
    /// The command that opens the previewed file from the Project tab, a template like
    /// `editor.command`. Empty: $VISUAL, $EDITOR, then zed, code or subl on `PATH`.
    pub project_editor: String,
    pub profile: ProfileSettings,
    pub posture: PostureSettings,
    /// Maximum running jobs per agent across all rooms.
    pub chairs: BTreeMap<String, usize>,
    /// Per agent and kind: what a call above a limit does, `above_default.<agent>.<kind>`.
    pub above_default: BTreeMap<String, BTreeMap<String, AboveDefault>>,
    /// Per account id: the permission marks of models and efforts. Stored as
    /// `{"model_permissions": {"accounts": {...}}}`. They decide whether a call may start.
    #[serde(with = "accounts_wrapper")]
    pub model_permissions: BTreeMap<String, AccountPermissions>,
    pub statusline: StatuslineSettings,
    pub on_finish: OnFinishSettings,
    pub approvals: Approvals,
    pub garden: Garden,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            language: "en".into(),
            startup: Startup::default(),
            theme_file: String::new(),
            roomia_binary: String::new(),
            sidebar: Sidebar::default(),
            poll: Poll::default(),
            quota: Quota::default(),
            jobs: Jobs::default(),
            close: Close::default(),
            leader: Leader::default(),
            switch: Switch::default(),
            terminal: Terminal::default(),
            render: Render::default(),
            editor: Editor::default(),
            project_editor: String::new(),
            profile: ProfileSettings::default(),
            posture: PostureSettings::default(),
            chairs: BTreeMap::new(),
            above_default: BTreeMap::new(),
            model_permissions: BTreeMap::new(),
            statusline: StatuslineSettings::default(),
            on_finish: OnFinishSettings::default(),
            approvals: Approvals::default(),
            garden: Garden::default(),
        }
    }
}

/// What a call that goes above a limit does. A missing entry is `Ask`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AboveDefault {
    /// The limit is fixed: the call is refused and no card opens.
    Deny,
    /// Ask the user unless a standing account policy decides.
    #[default]
    Ask,
    /// A written reason authorizes the call with no card; the reason is kept with the job.
    Reason,
}

/// The [`AboveDefault`] mode of one agent for each kind of limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AboveModes {
    pub role: AboveDefault,
    pub caps: AboveDefault,
}

pub(super) const ABOVE_KINDS: [&str; 2] = ["role", "caps"];
pub(super) const ABOVE_WORDS: &[&str] = &["ask", "deny", "reason"];

pub(super) fn parse_above_key(key: &str) -> Option<(&str, &str)> {
    let (agent, kind) = key.strip_prefix("above_default.")?.split_once('.')?;
    (!agent.trim().is_empty() && ABOVE_KINDS.contains(&kind)).then_some((agent, kind))
}

pub(super) fn check_above_value(key: &str, value: &Value) -> Result<(), String> {
    match value.as_str() {
        Some(word) if ABOVE_WORDS.contains(&word) => Ok(()),
        _ => Err(format!("{key} must be one of {}", ABOVE_WORDS.join(", "))),
    }
}

/// What a model or effort may do when a call names it. A missing mark is `Ask`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ModelPermission {
    Blocked,
    #[default]
    Ask,
    Direct,
}

impl ModelPermission {
    pub const ALL: [Self; 3] = [Self::Blocked, Self::Ask, Self::Direct];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Blocked => "blocked",
            Self::Ask => "ask",
            Self::Direct => "direct",
        }
    }
}

/// The marks of one account, keyed by exact model id or effort id.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AccountPermissions {
    pub models: BTreeMap<String, ModelPermission>,
    pub efforts: BTreeMap<String, ModelPermission>,
}

/// Serde for `model_permissions`: the accounts map lives under an `accounts` key in the file.
mod accounts_wrapper {
    use super::AccountPermissions;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};
    use std::collections::BTreeMap;

    type Accounts = BTreeMap<String, AccountPermissions>;

    #[derive(Serialize)]
    struct Out<'a> {
        accounts: &'a Accounts,
    }

    #[derive(Deserialize, Default)]
    #[serde(default)]
    struct In {
        accounts: Accounts,
    }

    pub fn serialize<S: Serializer>(accounts: &Accounts, serializer: S) -> Result<S::Ok, S::Error> {
        Out { accounts }.serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Accounts, D::Error> {
        Ok(In::deserialize(deserializer)?.accounts)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Startup {
    /// `none`, `last` (the room selected when the app last closed) or a room folder.
    pub room: String,
    /// The tab a room opens on: `leader`, `jobs` or `memory`.
    pub tab: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sidebar {
    pub show_temporary: bool,
    pub show_missing: bool,
    /// Rooms the app leaves out of its sidebar list, by room id (the room folder's path for a
    /// room without one). The rooms themselves are not touched. See [`HIDDEN_ROOMS_KEY`].
    pub hidden_rooms: Vec<String>,
}

/// The dotted key of [`Sidebar::hidden_rooms`]: a list of text, edited by the app's Hide and
/// Show or by hand.
pub const HIDDEN_ROOMS_KEY: &str = "sidebar.hidden_rooms";

pub(super) fn check_hidden_rooms(value: &Value) -> Result<(), String> {
    match value.as_array() {
        Some(ids) if ids.iter().all(Value::is_string) => Ok(()),
        _ => Err(format!(
            "{HIDDEN_ROOMS_KEY} must be a list of room ids ([\"...\"])"
        )),
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Poll {
    pub registry_ms: u64,
    pub room_ms: u64,
    pub wake_ms: u64,
    pub files_ms: u64,
    pub jobs_ms: u64,
    pub memory_ms: u64,
    pub activity_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Quota {
    pub refresh_timeout_s: u64,
    pub error_visible_s: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Jobs {
    pub cancel_error_visible_s: u64,
    pub cancel_timeout_s: u64,
    pub reply_preview_kib: u64,
    pub progress_bytes: u64,
    pub review_overdue_minutes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Close {
    pub confirm_running: bool,
    pub cancel_wait_s: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Leader {
    pub end_grace_ms: u64,
    /// `terminal` or `chat`: how the app shows a leader pane. A room's `[leader] view` wins.
    pub view: String,
    /// Quiet seconds with unread mail before the leader pane says so; 0 turns the notice off.
    pub idle_mail_s: u64,
}

/// How the app shows a leader pane.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LeaderViewMode {
    #[default]
    Terminal,
    Chat,
}

pub(super) const LEADER_VIEWS: &[&str] = &["terminal", "chat"];

impl std::str::FromStr for LeaderViewMode {
    type Err = anyhow::Error;

    fn from_str(word: &str) -> Result<Self> {
        match word {
            "terminal" => Ok(Self::Terminal),
            "chat" => Ok(Self::Chat),
            _ => anyhow::bail!("the leader view must be one of {}", LEADER_VIEWS.join(", ")),
        }
    }
}

/// The `[leader] view` override in a room.toml's text. `None` when the room sets none, or what it
/// holds cannot be read, so the general setting applies.
pub fn room_leader_view(room_toml: &str) -> Option<LeaderViewMode> {
    let root = toml::from_str::<toml::Table>(room_toml).ok()?;
    root.get("leader")?.get("view")?.as_str()?.parse().ok()
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Switch {
    pub timeout_s: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Terminal {
    pub quit_grace_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Render {
    /// The graphics card the app draws on: `auto` (the renderer's own choice, the default),
    /// `integrated` or `discrete`.
    pub gpu: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Editor {
    /// The command that opens a file from the app, as a template split into arguments without a
    /// shell: `{file}`, `{line}` and `{col}` are replaced, and quotes group words. Empty: the
    /// system's default app for the file.
    pub command: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProfileSettings {
    /// Default profile for `roomia init`.
    pub default: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PostureSettings {
    /// `auto`, `conserve`, `balanced` or `spend`.
    pub mode: String,
    /// Account name for the leader when automatic detection picks the wrong one.
    #[serde(deserialize_with = "null_as_empty")]
    pub leader: String,
    pub tight_used: f64,
    pub ahead_of_pace: f64,
    pub spare_left: f64,
    pub spare_within: f64,
    pub avoid_used: f64,
    pub stale_minutes: u64,
    pub remind_minutes: u64,
    #[serde(deserialize_with = "null_as_empty")]
    pub conserve: String,
    #[serde(deserialize_with = "null_as_empty")]
    pub balanced: String,
    #[serde(deserialize_with = "null_as_empty")]
    pub spend: String,
    #[serde(deserialize_with = "null_as_empty")]
    pub unknown: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StatuslineSettings {
    pub keep_prompts: usize,
    pub keep_minutes: f64,
    /// `auto` or `leader`.
    pub dismiss: String,
    pub leader_grace: f64,
    pub quota: bool,
    pub role: bool,
    pub chair: bool,
    pub time: bool,
    pub account: bool,
    /// `auto`, `always` or `never`.
    pub model: String,
    pub default_models: BTreeMap<String, String>,
    /// `text` (the default) or `nerd`.
    pub icons: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct OnFinishSettings {
    pub report: bool,
    pub channel: bool,
    pub leave_after: f64,
    /// `short`, `normal` (the default), or `full`.
    pub verbosity: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Garden {
    /// Batches `roomia vault garden --apply` may run at once; the room's free chairs apply too.
    pub max_parallel: usize,
}

/// A standing decision for an account and approval kind.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalTimeout {
    /// Allow this request without prompting.
    Allow,
    /// Refuse this request without prompting.
    #[default]
    Deny,
}

/// Standing decisions in `approvals.accounts` in settings.json.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Approvals {
    /// Standing decisions by account id and request kind. An absent entry asks the user.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub accounts: BTreeMap<String, BTreeMap<String, ApprovalTimeout>>,
}

impl Approvals {
    pub fn policy(
        &self,
        account: &str,
        kind: crate::call_approval::Kind,
    ) -> Option<ApprovalTimeout> {
        self.accounts.get(account)?.get(kind.name()).copied()
    }

    /// A pending request always expires as a refusal.
    pub fn timeout(&self, _kind: crate::call_approval::Kind) -> ApprovalTimeout {
        ApprovalTimeout::Deny
    }
}

fn null_as_empty<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<String>::deserialize(deserializer)?.unwrap_or_default())
}

impl Default for Startup {
    fn default() -> Self {
        Self {
            room: "none".into(),
            tab: "leader".into(),
        }
    }
}

impl Default for Poll {
    fn default() -> Self {
        Self {
            registry_ms: 3000,
            room_ms: 1000,
            wake_ms: 1000,
            files_ms: 2000,
            jobs_ms: 2000,
            memory_ms: 5000,
            activity_ms: 800,
        }
    }
}

impl Default for Quota {
    fn default() -> Self {
        Self {
            refresh_timeout_s: 60,
            error_visible_s: 6,
        }
    }
}

impl Default for Jobs {
    fn default() -> Self {
        Self {
            cancel_error_visible_s: 8,
            cancel_timeout_s: 30,
            reply_preview_kib: 256,
            progress_bytes: 2048,
            review_overdue_minutes: 60,
        }
    }
}

impl Default for Close {
    fn default() -> Self {
        Self {
            confirm_running: true,
            cancel_wait_s: 35,
        }
    }
}

impl Default for Leader {
    fn default() -> Self {
        Self {
            end_grace_ms: 1500,
            view: "terminal".into(),
            idle_mail_s: 60,
        }
    }
}

impl Default for Switch {
    fn default() -> Self {
        Self { timeout_s: 600 }
    }
}

impl Default for Terminal {
    fn default() -> Self {
        Self { quit_grace_ms: 500 }
    }
}

impl Default for Render {
    fn default() -> Self {
        Self { gpu: "auto".into() }
    }
}

impl Default for ProfileSettings {
    fn default() -> Self {
        Self {
            default: crate::profile::STANDARD.into(),
        }
    }
}

impl Default for PostureSettings {
    fn default() -> Self {
        Self {
            mode: "auto".into(),
            leader: String::new(),
            tight_used: 80.0,
            ahead_of_pace: 20.0,
            spare_left: 30.0,
            spare_within: 0.15,
            avoid_used: 90.0,
            stale_minutes: 30,
            remind_minutes: 0,
            conserve: String::new(),
            balanced: String::new(),
            spend: String::new(),
            unknown: String::new(),
        }
    }
}

impl Default for StatuslineSettings {
    fn default() -> Self {
        Self {
            keep_prompts: 5,
            keep_minutes: 15.0,
            dismiss: "auto".into(),
            leader_grace: 120.0,
            quota: true,
            role: true,
            chair: true,
            time: true,
            account: true,
            model: "auto".into(),
            default_models: BTreeMap::new(),
            icons: "text".into(),
        }
    }
}

impl Default for OnFinishSettings {
    fn default() -> Self {
        Self {
            report: true,
            channel: true,
            leave_after: 2.0,
            verbosity: "normal".into(),
        }
    }
}

impl Default for Garden {
    fn default() -> Self {
        Self { max_parallel: 1 }
    }
}

/// The built-in starting mark of `model` for `account`, if it has one. It applies only while the
/// settings file has no mark for that model.
pub fn builtin_model_mark(account: &str, model: &str) -> Option<ModelPermission> {
    let direct = match crate::models::program_of(account) {
        "codex" => model == "gpt-6.3-astra",
        "claude" => matches!(
            model,
            "claude-sonnet-5-5" | "claude-sonnet-5-6" | "claude-haiku-5-5"
        ),
        "agy" => model == "gemini-4-neon" || model.starts_with("gemini-4-neon-"),
        _ => false,
    };
    direct.then_some(ModelPermission::Direct)
}

impl Settings {
    /// The `above_default` modes of an agent. Each kind takes the agent's own entry, else its
    /// account's, else `Ask`.
    pub fn above_modes(&self, agent: &str, account: &str) -> AboveModes {
        let mode = |kind: &str| {
            [agent, account]
                .iter()
                .find_map(|name| self.above_default.get(*name)?.get(kind).copied())
                .unwrap_or_default()
        };
        AboveModes {
            role: mode("role"),
            caps: mode("caps"),
        }
    }

    /// The model of the `local` agent: the first one marked direct for the account `local`, else
    /// the built-in one.
    pub fn local_model(&self) -> &str {
        self.model_permissions
            .get("local")
            .and_then(|entry| {
                entry
                    .models
                    .iter()
                    .find(|(_, mark)| **mark == ModelPermission::Direct)
            })
            .map_or(crate::adapters::local::DEFAULT_MODEL, |(model, _)| model)
    }

    /// The mark of `model` (exact id) for `account`. A mark in the file wins, an explicit `Ask`
    /// included; otherwise the built-in mark, else `Ask`.
    pub fn model_mark(&self, account: &str, model: &str) -> ModelPermission {
        self.model_permissions
            .get(account)
            .and_then(|entry| entry.models.get(model))
            .copied()
            .or_else(|| builtin_model_mark(account, model))
            .unwrap_or_default()
    }

    /// The mark of `effort` (exact id) for `account`; `Ask` when missing.
    pub fn effort_mark(&self, account: &str, effort: &str) -> ModelPermission {
        self.model_permissions
            .get(account)
            .and_then(|entry| entry.efforts.get(effort))
            .copied()
            .unwrap_or_default()
    }

    /// The default of one setting, as it would appear in the file.
    pub fn default_value(key: &str) -> Option<Value> {
        let defaults = serde_json::to_value(Self::default()).ok()?;
        get(defaults.as_object()?, key).cloned()
    }

    /// The value of one setting, from these settings.
    pub fn value(&self, key: &str) -> Option<Value> {
        let value = serde_json::to_value(self).ok()?;
        get(value.as_object()?, key).cloned()
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::test_support::*;
    use super::*;

    #[test]
    fn builtin_model_marks() {
        let mut settings = Settings::default();
        for (account, model) in [
            ("codex", "gpt-6.3-astra"),
            ("claude", "claude-sonnet-5-5"),
            ("claude", "claude-sonnet-5-6"),
            ("claude", "claude-haiku-5-5"),
            ("claude3", "claude-sonnet-5-5"),
            ("claude2", "claude-haiku-5-5"),
            ("agy", "gemini-4-neon"),
            ("agy", "gemini-4-neon-high"),
        ] {
            assert_eq!(settings.model_mark(account, model), ModelPermission::Direct);
            assert_eq!(
                builtin_model_mark(account, model),
                Some(ModelPermission::Direct)
            );
        }
        for (account, model) in [
            ("codex", "gpt-6.3"),
            ("claude", "claude-opus-5-5"),
            ("agy", "gemini-4-carbon"),
            ("agy", "gemini-4-neonx"),
            ("cursor", "claude-sonnet-5-5"),
        ] {
            assert_eq!(settings.model_mark(account, model), ModelPermission::Ask);
            assert_eq!(builtin_model_mark(account, model), None);
        }
        assert_eq!(settings.effort_mark("claude", "high"), ModelPermission::Ask);
        for (mark, wanted) in [
            (ModelPermission::Ask, ModelPermission::Ask),
            (ModelPermission::Blocked, ModelPermission::Blocked),
        ] {
            let entry = settings
                .model_permissions
                .entry("claude".into())
                .or_default();
            entry.models.insert("claude-sonnet-5-5".into(), mark);
            assert_eq!(settings.model_mark("claude", "claude-sonnet-5-5"), wanted);
            // Another model of the same account still gets its built-in mark.
            assert_eq!(
                settings.model_mark("claude", "claude-haiku-5-5"),
                ModelPermission::Direct
            );
        }
    }

    #[test]
    fn above_default_modes_default_to_ask_and_are_checked() {
        let (_dir, path) = file(r#"{"above_default": {"claude": {"role": "deny"}}}"#);
        let mut loaded = SettingsFile::load(&path).unwrap();
        assert!(loaded.unknown().is_empty());
        let modes = loaded.settings().above_modes("claude", "claude");
        assert_eq!(modes.role, AboveDefault::Deny);
        assert_eq!(modes.caps, AboveDefault::Ask);
        // An agent without an entry takes its account's; with neither, every kind asks.
        assert_eq!(loaded.settings().above_modes("review", "claude"), modes);
        assert_eq!(
            loaded.settings().above_modes("codex", "codex"),
            AboveModes::default()
        );
        loaded
            .set("above_default.codex.caps", json!("reason"))
            .unwrap();
        assert_eq!(
            loaded.settings().above_modes("codex", "codex").caps,
            AboveDefault::Reason
        );
        assert!(
            loaded
                .set("above_default.codex.caps", json!("allow"))
                .is_err()
        );
        assert!(
            loaded
                .set("above_default.codex.tokens", json!("ask"))
                .is_err()
        );
        loaded.unset("above_default.codex.caps").unwrap();
        assert!(!loaded.settings().above_default.contains_key("codex"));
        // An agent entry for one kind keeps the account's other kinds.
        loaded
            .set("above_default.review.caps", json!("reason"))
            .unwrap();
        let review = loaded.settings().above_modes("review", "claude");
        assert_eq!(review.caps, AboveDefault::Reason);
        assert_eq!(review.role, AboveDefault::Deny);
        let (_dir, path) = file(r#"{"above_default": {"claude": {"role": "never"}}}"#);
        let error = format!("{:#}", SettingsFile::load(&path).unwrap_err());
        assert!(
            error.contains("above_default.claude.role must be one of"),
            "{error}"
        );
    }

    #[test]
    fn the_local_model_is_the_first_one_marked_direct() {
        let (_dir, path) = file(
            r#"{"model_permissions": {"accounts": {"local": {"models":
                {"local/a": "blocked", "local/b": "direct", "local/c": "direct"}}}}}"#,
        );
        let loaded = SettingsFile::load(&path).unwrap();
        assert_eq!(loaded.settings().local_model(), "local/b");
        assert_eq!(
            Settings::default().local_model(),
            crate::adapters::local::DEFAULT_MODEL
        );
    }

    #[test]
    fn leader_view_defaults_to_the_terminal_and_a_room_can_override_it() {
        let default = Settings::default().leader.view;
        assert_eq!(
            default.parse::<LeaderViewMode>().ok(),
            Some(LeaderViewMode::Terminal)
        );
        for word in LEADER_VIEWS {
            assert!(word.parse::<LeaderViewMode>().is_ok(), "{word}");
        }
        assert_eq!(
            room_leader_view("[leader]\nview = \"chat\"\n"),
            Some(LeaderViewMode::Chat)
        );
        assert_eq!(
            room_leader_view("[leader]\nview = \"terminal\"\n"),
            Some(LeaderViewMode::Terminal)
        );
        for none in [
            "",
            "[leader]\nmax_unread = 1\n",
            "[leader]\nview = \"split\"\n",
            "[leader]\nview = 1\n",
            "not toml [",
        ] {
            assert_eq!(room_leader_view(none), None, "{none}");
        }
    }
}
