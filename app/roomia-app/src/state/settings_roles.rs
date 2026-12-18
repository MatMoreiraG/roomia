//! Presentation state for the roles part of the Settings page. Pure data, no GPUI types.
//!
//! The core keeps `default_role`, `Assignment`, `senior_capable` and `SandboxMode` crate-private,
//! so this file mirrors them and names the source of each copy. Only `roles::Role` and
//! `agent_limits` are read from the core.
use roomia_core::{agent_limits, roles::Role};

/// User-facing strings for the role dropdown and fixed role summaries, routed through
/// `roomia_i18n::t`.
pub mod text {
    use roomia_core::roles::Role;
    use roomia_i18n::t;

    use super::EditAccess;

    pub fn highest_role_label() -> &'static str {
        t(
            "settings.routing.highest_role",
            "Highest role without approval",
        )
    }

    pub fn highest_role_help() -> &'static str {
        t(
            "settings.routing.highest_role_help",
            "A call asking for a higher role waits for your approval in the app.",
        )
    }

    pub fn role_name(role: Role) -> &'static str {
        match role {
            Role::Viewer => t("settings.roles.intern", "Intern"),
            Role::Contributor => t("settings.roles.junior", "Junior"),
            Role::Operator => t("settings.roles.senior", "Senior"),
        }
    }

    pub fn default_tag() -> &'static str {
        t("settings.roles.default_tag", "default")
    }

    pub fn role_descriptions_heading() -> &'static str {
        t("settings.roles.heading", "Roles (fixed)")
    }

    pub fn edit_access(access: EditAccess) -> &'static str {
        match access {
            EditAccess::DeliverablesOnly => t(
                "settings.roles.edits.deliverables",
                "Edits deliverables/ only",
            ),
            EditAccess::OwnCopy => t(
                "settings.roles.edits.own_copy",
                "Edits its own copy of the workspace",
            ),
        }
    }

    pub fn shell_access(shell: bool) -> &'static str {
        if shell {
            t("settings.roles.shell.on", "shell access")
        } else {
            t("settings.roles.shell.off", "no shell")
        }
    }

    pub fn minutes_unit() -> &'static str {
        t("settings.roles.minutes_unit", "min")
    }

    pub fn max_effort_prefix() -> &'static str {
        t("settings.roles.max_effort_prefix", "max effort")
    }

    pub fn token_warning_label() -> &'static str {
        t("settings.roles.token_warning", "warning")
    }

    pub fn token_hard_cap_label() -> &'static str {
        t("settings.roles.token_hard_cap", "hard cap tokens")
    }

    pub fn senior_off_note() -> &'static str {
        t(
            "settings.roles.senior_off_note",
            "Senior is off for this room; calls default to",
        )
    }

    pub fn cannot_run_as() -> &'static str {
        t("settings.roles.cannot_run_as", "Cannot run as")
    }

    pub fn or_joiner() -> &'static str {
        t("settings.roles.or_joiner", " or ")
    }

    pub fn needs_sandbox_required() -> &'static str {
        t(
            "settings.roles.needs_sandbox_required",
            "Needs the sandbox required.",
        )
    }

    pub fn agy_senior_restriction() -> &'static str {
        t(
            "settings.roles.agy_senior_restriction",
            "As senior it needs the sandbox required and the sandbox home set to hide-secrets or private.",
        )
    }
}

/// What a role may do, as the Settings page shows it. Numbers copied from
/// `Role::capabilities` (crates/roomia-core/src/roles.rs, `max_time`, `max_effort`, `max_tokens`,
/// `hard_max_tokens`), which is crate-private.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleSummary {
    pub role: Role,
    pub edits: EditAccess,
    pub shell: bool,
    pub minutes: u64,
    pub max_effort: &'static str,
    pub warning_tokens: u64,
    pub hard_cap_tokens: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditAccess {
    /// Edits only its own report under `deliverables/`: `EditScope::Deliverables`.
    DeliverablesOnly,
    /// Edits files in its own copy of the workspace: `EditScope::Workspace`.
    OwnCopy,
}

impl RoleSummary {
    pub fn of(role: Role) -> Self {
        let intern = role == Role::Viewer;
        Self {
            role,
            edits: if intern {
                EditAccess::DeliverablesOnly
            } else {
                EditAccess::OwnCopy
            },
            shell: role == Role::Operator,
            minutes: if intern { 15 } else { 60 },
            max_effort: if intern { "medium" } else { "max" },
            warning_tokens: if intern { 120_000 } else { 300_000 },
            hard_cap_tokens: if intern { 360_000 } else { 3_000_000 },
        }
    }

    pub fn all() -> [Self; 3] {
        Role::ALL.map(Self::of)
    }

    /// Read-only description of this role's access and numeric limits.
    pub fn description(&self) -> String {
        format!(
            "{} · {} · {} {} · {} {} · {} {} / {} {}",
            text::edit_access(self.edits),
            text::shell_access(self.shell),
            self.minutes,
            text::minutes_unit(),
            text::max_effort_prefix(),
            self.max_effort,
            format_tokens(self.warning_tokens),
            text::token_warning_label(),
            format_tokens(self.hard_cap_tokens),
            text::token_hard_cap_label(),
        )
    }
}

fn format_tokens(tokens: u64) -> String {
    if tokens >= 1_000_000 && tokens.is_multiple_of(1_000_000) {
        format!("{}M", tokens / 1_000_000)
    } else if tokens >= 1_000 && tokens.is_multiple_of(1_000) {
        format!("{}k", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

/// The agent's built-in highest role: `default_role` in roles.rs.
pub fn built_in_role(adapter: &str) -> Role {
    match adapter {
        "codex" | "claude" | "cursor" | "devin" | "opencode" | "copilot" => Role::Contributor,
        _ => Role::Viewer,
    }
}

/// The role keys of one agent in routing.toml, as read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentRoleSetting {
    pub role: Option<String>,
    pub default_role: Option<String>,
    pub max_role: Option<String>,
    /// The legacy `roles` list.
    pub roles: Option<Vec<String>>,
}

impl AgentRoleSetting {
    /// The configured ceiling and the key that set it. Mirrors `Assignment::take`: the legacy
    /// `roles` list outranks `role`; `role = "auto"` reads `max_role`, else `default_role`.
    pub fn ceiling(&self) -> Option<(Role, &'static str)> {
        if let Some(listed) = &self.roles {
            let top = listed
                .iter()
                .filter_map(|name| name.parse::<Role>().ok())
                .max()
                .unwrap_or(Role::Viewer);
            return Some((top, "roles"));
        }
        let parse = |name: &str, key| name.parse::<Role>().ok().map(|role| (role, key));
        match self.role.as_deref() {
            Some("auto") => match (&self.max_role, &self.default_role) {
                (Some(name), _) => parse(name, "max_role"),
                (None, Some(name)) => parse(name, "default_role"),
                (None, None) => None,
            },
            Some(name) => parse(name, "role"),
            None => None,
        }
    }
}

/// The room's role policy: `roles::Policy::senior` (`[roles] senior`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RolesPolicy {
    pub senior: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentRoleRow {
    pub agent: String,
    pub built_in: Role,
    pub configured: Option<Role>,
    pub effective: Role,
    /// Set when trust lowered the ceiling below the configured one.
    pub lowered_reason: Option<String>,
    pub senior_on: bool,
    /// The role a call with no role gets.
    pub default_role: Role,
    pub restrictions: Vec<String>,
}

pub struct AgentRoleInput<'a> {
    pub agent: &'a str,
    pub adapter: &'a str,
    pub setting: AgentRoleSetting,
}

pub fn agent_role_row(agent: &AgentRoleInput, policy: RolesPolicy, trusted: bool) -> AgentRoleRow {
    let built_in = built_in_role(agent.adapter);
    let configured = agent.setting.ceiling();
    let (effective, lowered_reason) = match configured {
        Some((role, _)) if trusted || role <= built_in => (role, None),
        Some((role, key)) => (
            built_in,
            Some(format!(
                "This folder is not trusted, so {}.{key} = {role} cannot raise the highest role above {built_in}.",
                agent.agent
            )),
        ),
        None => (built_in, None),
    };
    // `Policy::default_for`: the ceiling, or junior while senior is off.
    let default_role = if effective != Role::Operator || policy.senior {
        effective
    } else {
        Role::Contributor.min(effective)
    };
    let mut restrictions = Vec::new();
    if let Some((roles, reason)) = agent_limits::locked_roles(agent.adapter) {
        let names: Vec<_> = roles.iter().map(|r| r.name()).collect();
        restrictions.push(format!(
            "{} {}. {reason}",
            text::cannot_run_as(),
            names.join(text::or_joiner())
        ));
    }
    if let Some(limit) = agent_limits::sandbox_lock(agent.adapter) {
        restrictions.push(format!(
            "{} {}",
            text::needs_sandbox_required(),
            limit.reason
        ));
    }
    // adapters/agy.rs `check_tool_role`: agy as senior needs the sandbox on and a hidden home.
    if agent.adapter == "agy" {
        restrictions.push(text::agy_senior_restriction().to_owned());
    }
    AgentRoleRow {
        agent: agent.agent.to_owned(),
        built_in,
        configured: configured.map(|(role, _)| role),
        effective,
        lowered_reason,
        senior_on: policy.senior,
        default_role,
        restrictions,
    }
}

/// The roles `adapter` can run, lowest first (excluding roles locked by `agent_limits`).
pub fn allowed_roles(adapter: &str) -> Vec<Role> {
    Role::ALL
        .into_iter()
        .filter(|&role| agent_limits::role_lock(adapter, role).is_none())
        .collect()
}

fn role_label(role: Role, is_default: bool) -> String {
    if is_default {
        format!("{} ({})", text::role_name(role), text::default_tag())
    } else {
        text::role_name(role).to_owned()
    }
}

/// One selectable entry in an agent's "Highest role without approval" dropdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleOption {
    pub role: Role,
    pub label: String,
}

impl RoleOption {
    /// Value written to `routing.toml` (`"intern"`, `"junior"`, or `"senior"`).
    pub fn value(&self) -> &'static str {
        self.role.name()
    }
}

/// Presentation state for one agent's "Highest role without approval" dropdown and notes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoleMenu {
    pub row: AgentRoleRow,
    pub options: Vec<RoleOption>,
}

impl RoleMenu {
    pub fn new(input: &AgentRoleInput, policy: RolesPolicy, trusted: bool) -> Self {
        let row = agent_role_row(input, policy, trusted);
        let options = allowed_roles(input.adapter)
            .into_iter()
            .map(|role| RoleOption {
                role,
                label: role_label(role, role == row.built_in),
            })
            .collect();
        Self { row, options }
    }

    /// Value currently represented by the dropdown (`"intern"`, `"junior"`, or `"senior"`).
    pub fn current_value(&self) -> &'static str {
        self.row.configured.unwrap_or(self.row.built_in).name()
    }

    /// Label shown on the closed dropdown button.
    pub fn shown_label(&self) -> String {
        let current = self.row.configured.unwrap_or(self.row.built_in);
        role_label(current, current == self.row.built_in)
    }

    pub fn choices(&self) -> impl Iterator<Item = (&str, &str)> {
        self.options
            .iter()
            .map(|option| (option.label.as_str(), option.value()))
    }
}

/// Mirror of the crate-private `platform::SandboxMode`.
#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxMode {
    Required,
    BestEffort,
    Off,
}

/// True only when senior is being turned on for an agent whose sandbox is not required.
#[allow(dead_code)]
pub fn senior_needs_confirmation(sandbox: SandboxMode, senior_on: bool) -> bool {
    senior_on && sandbox != SandboxMode::Required
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SeniorWithoutSandbox {
    TurnSandboxOnAndContinue,
    ContinueWithoutSandbox,
    Cancel,
}

impl SeniorWithoutSandbox {
    pub fn confirmation_text() -> &'static str {
        "You are allowing an AI to run shell commands without a sandbox."
    }
}

/// What the dialog decided.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Cancelled,
    /// Save senior on, with the sandbox switched to required.
    SeniorWithSandbox,
    /// Save senior on, sandbox unchanged.
    SeniorWithoutSandbox,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    Choose,
    /// `ContinueWithoutSandbox` asks once more.
    SecondConfirmation,
    Done(Outcome),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SeniorConfirmation {
    pub step: Step,
}

impl Default for SeniorConfirmation {
    fn default() -> Self {
        Self::new()
    }
}

impl SeniorConfirmation {
    pub fn new() -> Self {
        Self { step: Step::Choose }
    }

    pub fn needs_second_confirmation(&self) -> bool {
        self.step == Step::SecondConfirmation
    }

    pub fn choose(&mut self, choice: SeniorWithoutSandbox) {
        if self.step != Step::Choose {
            return;
        }
        self.step = match choice {
            SeniorWithoutSandbox::TurnSandboxOnAndContinue => {
                Step::Done(Outcome::SeniorWithSandbox)
            }
            SeniorWithoutSandbox::ContinueWithoutSandbox => Step::SecondConfirmation,
            SeniorWithoutSandbox::Cancel => Step::Done(Outcome::Cancelled),
        };
    }

    pub fn confirm_second(&mut self, yes: bool) {
        if self.step == Step::SecondConfirmation {
            self.step = Step::Done(if yes {
                Outcome::SeniorWithoutSandbox
            } else {
                Outcome::Cancelled
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input<'a>(
        agent: &'a str,
        adapter: &'a str,
        setting: AgentRoleSetting,
    ) -> AgentRoleInput<'a> {
        AgentRoleInput {
            agent,
            adapter,
            setting,
        }
    }
    fn role(name: &str) -> AgentRoleSetting {
        AgentRoleSetting {
            role: Some(name.into()),
            ..Default::default()
        }
    }
    const ON: RolesPolicy = RolesPolicy { senior: true };
    const OFF: RolesPolicy = RolesPolicy { senior: false };

    #[test]
    fn summaries_match_the_code() {
        let [i, j, s] = RoleSummary::all();
        assert_eq!(
            (
                i.edits,
                i.shell,
                i.minutes,
                i.max_effort,
                i.warning_tokens,
                i.hard_cap_tokens
            ),
            (
                EditAccess::DeliverablesOnly,
                false,
                15,
                "medium",
                120_000,
                360_000
            )
        );
        assert_eq!(
            (
                j.edits,
                j.shell,
                j.minutes,
                j.max_effort,
                j.warning_tokens,
                j.hard_cap_tokens
            ),
            (EditAccess::OwnCopy, false, 60, "max", 300_000, 3_000_000)
        );
        let senior_as_junior = RoleSummary {
            role: Role::Contributor,
            ..s.clone()
        };
        assert_eq!(senior_as_junior, RoleSummary { shell: true, ..j });
        assert!(s.shell);
    }

    #[test]
    fn built_in_defaults() {
        for a in ["codex", "claude", "cursor", "devin", "opencode", "copilot"] {
            assert_eq!(built_in_role(a), Role::Contributor, "{a}");
        }
        for a in ["agy", "local", "other"] {
            assert_eq!(built_in_role(a), Role::Viewer, "{a}");
        }
    }

    #[test]
    fn unset_uses_built_in() {
        let row = agent_role_row(&input("codex", "codex", Default::default()), ON, true);
        assert_eq!(
            (row.configured, row.effective, row.default_role),
            (None, Role::Contributor, Role::Contributor)
        );
        assert!(row.lowered_reason.is_none() && row.restrictions.is_empty() && row.senior_on);
    }

    #[test]
    fn untrusted_lowers_a_raised_ceiling_with_reason() {
        let row = agent_role_row(&input("codex", "codex", role("senior")), ON, false);
        assert_eq!(
            (row.configured, row.effective),
            (Some(Role::Operator), Role::Contributor)
        );
        assert!(row.lowered_reason.unwrap().contains("codex.role"));
        let row = agent_role_row(&input("codex", "codex", role("senior")), ON, true);
        assert_eq!(row.effective, Role::Operator);
        assert!(row.lowered_reason.is_none());
        // Lowering is never blocked by trust.
        let row = agent_role_row(&input("codex", "codex", role("intern")), ON, false);
        assert_eq!(row.effective, Role::Viewer);
    }

    #[test]
    fn senior_off_defaults_to_junior() {
        let row = agent_role_row(&input("codex", "codex", role("senior")), OFF, true);
        assert_eq!(
            (row.effective, row.default_role, row.senior_on),
            (Role::Operator, Role::Contributor, false)
        );
        let row = agent_role_row(&input("agy", "agy", Default::default()), OFF, true);
        assert_eq!(row.default_role, Role::Viewer);
    }

    #[test]
    fn legacy_roles_outranks_role() {
        let setting = AgentRoleSetting {
            role: Some("intern".into()),
            roles: Some(vec!["viewer".into(), "operator".into(), "custom".into()]),
            ..Default::default()
        };
        assert_eq!(setting.ceiling(), Some((Role::Operator, "roles")));
        let empty = AgentRoleSetting {
            roles: Some(vec!["custom".into()]),
            ..Default::default()
        };
        assert_eq!(empty.ceiling(), Some((Role::Viewer, "roles")));
        let row = agent_role_row(&input("codex", "codex", setting), ON, false);
        assert_eq!(row.effective, Role::Contributor);
        assert!(row.lowered_reason.unwrap().contains("codex.roles"));
    }

    #[test]
    fn auto_reads_max_then_default_role() {
        let s = |max: Option<&str>, def: Option<&str>| AgentRoleSetting {
            role: Some("auto".into()),
            max_role: max.map(Into::into),
            default_role: def.map(Into::into),
            roles: None,
        };
        assert_eq!(
            s(Some("contributor"), Some("operator")).ceiling(),
            Some((Role::Contributor, "max_role"))
        );
        assert_eq!(
            s(None, Some("operator")).ceiling(),
            Some((Role::Operator, "default_role"))
        );
        assert_eq!(s(None, None).ceiling(), None);
        assert_eq!(AgentRoleSetting::default().ceiling(), None);
    }

    #[test]
    fn adapter_restrictions() {
        let agy = agent_role_row(&input("agy", "agy", Default::default()), ON, true);
        assert!(
            agy.restrictions
                .iter()
                .any(|r| r.starts_with("Cannot run as junior"))
        );
        assert!(agy.restrictions.iter().any(|r| r.contains("As senior")));
        for a in ["cursor", "devin"] {
            let row = agent_role_row(&input(a, a, Default::default()), ON, true);
            assert!(
                row.restrictions[0].starts_with("Cannot run as intern or junior"),
                "{a}"
            );
            assert_eq!(
                row.restrictions
                    .iter()
                    .any(|r| r.contains("sandbox required")),
                a == "devin"
            );
        }
        let local = agent_role_row(&input("local", "local", Default::default()), ON, true);
        assert!(local.restrictions[0].contains("junior or senior"));
        let claude = agent_role_row(&input("claude", "claude", Default::default()), ON, true);
        assert!(claude.restrictions.is_empty());
    }

    #[test]
    fn confirmation_only_when_senior_goes_on_without_required_sandbox() {
        assert!(senior_needs_confirmation(SandboxMode::Off, true));
        assert!(senior_needs_confirmation(SandboxMode::BestEffort, true));
        assert!(!senior_needs_confirmation(SandboxMode::Required, true));
        for m in [
            SandboxMode::Off,
            SandboxMode::BestEffort,
            SandboxMode::Required,
        ] {
            assert!(!senior_needs_confirmation(m, false));
        }
        assert_eq!(
            SeniorWithoutSandbox::confirmation_text(),
            "You are allowing an AI to run shell commands without a sandbox."
        );
    }

    #[test]
    fn choices_drive_the_state_machine() {
        let mut c = SeniorConfirmation::new();
        c.choose(SeniorWithoutSandbox::TurnSandboxOnAndContinue);
        assert_eq!(c.step, Step::Done(Outcome::SeniorWithSandbox));
        let mut c = SeniorConfirmation::new();
        c.choose(SeniorWithoutSandbox::Cancel);
        assert_eq!(c.step, Step::Done(Outcome::Cancelled));
        let mut c = SeniorConfirmation::new();
        c.choose(SeniorWithoutSandbox::ContinueWithoutSandbox);
        assert!(c.needs_second_confirmation());
        c.choose(SeniorWithoutSandbox::Cancel); // ignored mid-confirmation
        assert!(c.needs_second_confirmation());
        c.confirm_second(true);
        assert_eq!(c.step, Step::Done(Outcome::SeniorWithoutSandbox));
        let mut c = SeniorConfirmation::new();
        c.confirm_second(true); // no effect before the choice
        assert_eq!(c.step, Step::Choose);
        c.choose(SeniorWithoutSandbox::ContinueWithoutSandbox);
        c.confirm_second(false);
        assert_eq!(c.step, Step::Done(Outcome::Cancelled));
        assert!(!c.needs_second_confirmation());
    }

    #[test]
    fn role_menu_filters_locked_roles_and_marks_built_in_default() {
        let codex = RoleMenu::new(&input("codex", "codex", Default::default()), ON, true);
        assert_eq!(
            codex.choices().collect::<Vec<_>>(),
            [
                ("Intern", "intern"),
                ("Junior (default)", "junior"),
                ("Senior", "senior"),
            ]
        );
        assert_eq!(codex.current_value(), "junior");
        assert_eq!(codex.shown_label(), "Junior (default)");
        assert!(codex.row.restrictions.is_empty());

        let agy = RoleMenu::new(&input("agy", "agy", Default::default()), ON, true);
        assert_eq!(
            agy.choices().collect::<Vec<_>>(),
            [("Intern (default)", "intern"), ("Senior", "senior")]
        );
        assert_eq!(agy.current_value(), "intern");
        assert_eq!(agy.shown_label(), "Intern (default)");
        assert!(
            agy.row
                .restrictions
                .iter()
                .any(|r| r.starts_with("Cannot run as junior"))
        );

        let local = RoleMenu::new(&input("local", "local", Default::default()), ON, true);
        assert_eq!(
            local.choices().collect::<Vec<_>>(),
            [("Intern (default)", "intern")]
        );

        let cursor = RoleMenu::new(&input("cursor", "cursor", Default::default()), ON, true);
        assert_eq!(cursor.choices().collect::<Vec<_>>(), [("Senior", "senior")]);
        assert_eq!(cursor.current_value(), "junior");
        assert_eq!(cursor.shown_label(), "Junior (default)");

        let cursor_senior = RoleMenu::new(&input("cursor", "cursor", role("senior")), ON, true);
        assert_eq!(cursor_senior.current_value(), "senior");
        assert_eq!(cursor_senior.shown_label(), "Senior");
    }

    #[test]
    fn role_summaries_render_limits_for_all_three_roles() {
        let [intern, junior, senior] = RoleSummary::all();
        let i = intern.description();
        assert!(i.contains("deliverables/") && i.contains("no shell"));
        assert!(
            i.contains("15 min")
                && i.contains("medium")
                && i.contains("120k")
                && i.contains("360k")
        );
        let j = junior.description();
        assert!(j.contains("own copy") && j.contains("no shell"));
        assert!(
            j.contains("60 min") && j.contains("max") && j.contains("300k") && j.contains("3M")
        );
        let s = senior.description();
        assert!(s.contains("own copy") && s.contains("shell access"));
        assert!(
            s.contains("60 min") && s.contains("max") && s.contains("300k") && s.contains("3M")
        );
    }
}
