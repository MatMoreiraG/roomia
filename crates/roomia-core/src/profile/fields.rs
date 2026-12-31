//! The room profile field list shared by the Room settings tab, new-room form and setup.
//!
//! Each entry in [`ROOM_FIELDS`] describes one `room.toml` setting (key, label, control kind,
//! default, whether changes apply live, and short help text). [`for_profile`] pre-fills the form
//! from a profile; [`for_room`] overlays an existing room's values and marks differences against
//! its profile (`custom` or `leader`).

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use anyhow::{Context, Result};

use super::{
    AccountDir, Profile, custom,
    leader::{RoomFile, read_file},
};
use crate::settings::Applies;

/// What kind of value a room setting holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    Bool,
    Integer { min: i64, max: Option<i64> },
    Duration,
    Choice(&'static [&'static str]),
    Text,
    StringList,
}

/// A compile-time default for a room setting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DefaultValue {
    Bool(bool),
    Integer(i64),
    Text(&'static str),
    StringList(&'static [&'static str]),
    /// Chosen when the key is unset (from the machine); the text says how. Nothing is stored.
    Auto(&'static str),
    None,
}

impl DefaultValue {
    pub fn to_toml(self) -> Option<toml::Value> {
        match self {
            Self::Bool(value) => Some(toml::Value::Boolean(value)),
            Self::Integer(value) => Some(toml::Value::Integer(value)),
            Self::Text(value) => Some(toml::Value::String(value.to_owned())),
            Self::StringList(values) => Some(toml::Value::Array(
                values
                    .iter()
                    .map(|value| toml::Value::String((*value).to_owned()))
                    .collect(),
            )),
            Self::Auto(_) | Self::None => None,
        }
    }

    /// The default as the settings listing shows it.
    pub fn listing_text(self) -> String {
        match (self, self.to_toml()) {
            (Self::Auto(text), _) => text.to_owned(),
            (_, Some(value)) => value.to_string(),
            (_, None) => "unset".to_owned(),
        }
    }
}

/// One known room setting in `room.toml`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RoomField {
    pub key: &'static str,
    pub section: &'static str,
    pub label: &'static str,
    pub kind: FieldKind,
    pub applies: Applies,
    pub default: DefaultValue,
    pub help: &'static str,
}

impl RoomField {
    pub fn default_value(&self) -> Option<toml::Value> {
        self.default.to_toml()
    }
}

const fn integer(min: i64, max: Option<i64>) -> FieldKind {
    FieldKind::Integer { min, max }
}

/// Fixed room settings in the order the Room tab and new-room form show them.
/// Dynamic tables (`limits.ACCT.*`, `tests.folders.*`, `tests.env.*`, and `roles.ROLE.*` tables
/// left from before #98, which do nothing now) are returned alongside these by [`for_profile`]
/// and [`for_room`].
pub const ROOM_FIELDS: &[RoomField] = &[
    RoomField {
        key: "room.chairs",
        section: "room",
        label: "Chairs",
        kind: integer(1, None),
        applies: Applies::Live,
        default: DefaultValue::Auto(
            "auto: 1 on a machine with under 8 GiB RAM or under 4 CPU threads, else 2",
        ),
        help: "Maximum number of jobs running at once. Unset, roomia picks 1 or 2 from this machine's RAM and CPU threads.",
    },
    RoomField {
        key: "room.min_free_mem",
        section: "room",
        label: "Minimum free memory",
        kind: FieldKind::Text,
        applies: Applies::Live,
        default: DefaultValue::Auto("auto: 25% of total RAM"),
        help: "A queued job waits until this much memory is free, such as 4G; 0 for no limit, empty for 25% of RAM.",
    },
    RoomField {
        key: "workspace.path",
        section: "workspace",
        label: "Workspace path",
        kind: FieldKind::Text,
        applies: Applies::Live,
        default: DefaultValue::Text("."),
        help: "Relative to the folder holding .roomia, or an absolute path.",
    },
    RoomField {
        key: "workspace.worktrees",
        section: "workspace",
        label: "Job worktrees",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(true),
        help: "Give each writing job its own Git checkout.",
    },
    RoomField {
        key: "workspace.default_junior",
        section: "workspace",
        label: "Intern and junior workspace lock",
        kind: FieldKind::Choice(&["exclusive", "shared"]),
        applies: Applies::Live,
        default: DefaultValue::Text("exclusive"),
        help: "Workspace lock when worktrees are off, for intern and junior jobs.",
    },
    RoomField {
        key: "workspace.default_senior",
        section: "workspace",
        label: "Senior workspace lock",
        kind: FieldKind::Choice(&["exclusive", "shared"]),
        applies: Applies::Live,
        default: DefaultValue::Text("shared"),
        help: "Workspace lock when worktrees are off, for senior jobs.",
    },
    RoomField {
        key: "workspace.build_retention_days",
        section: "workspace",
        label: "Keep build folders (days)",
        kind: integer(0, None),
        applies: Applies::Live,
        default: DefaultValue::Integer(crate::call_policy::DEFAULT_BUILD_RETENTION_DAYS as i64),
        help: "Days an unused build folder is kept before it is removed; 0 keeps them all.",
    },
    RoomField {
        key: "calls.runner",
        section: "calls",
        label: "Call runner",
        kind: FieldKind::Choice(&["inline", "detached"]),
        applies: Applies::Live,
        default: DefaultValue::Text("inline"),
        help: "Run a waited call inside the caller, or in its own process that outlives it.",
    },
    RoomField {
        key: "calls.mode",
        section: "calls",
        label: "Call mode",
        kind: FieldKind::Choice(&["sync", "background", "auto"]),
        applies: Applies::Live,
        default: DefaultValue::Text("sync"),
        help: "Wait for replies, run in the background, or decide by sync_limit. MCP calls default to background when unset.",
    },
    RoomField {
        key: "calls.timeout",
        section: "calls",
        label: "Idle timeout",
        kind: FieldKind::Duration,
        applies: Applies::Live,
        default: DefaultValue::Text("10m"),
        help: "Stop a call after this long without output or file changes.",
    },
    RoomField {
        key: "calls.hard_timeout",
        section: "calls",
        label: "Hard timeout",
        kind: FieldKind::Duration,
        applies: Applies::Live,
        default: DefaultValue::Text("60m"),
        help: "Maximum total time a call may run.",
    },
    RoomField {
        key: "calls.sync_limit",
        section: "calls",
        label: "Sync limit",
        kind: FieldKind::Duration,
        applies: Applies::Live,
        default: DefaultValue::Text("5m"),
        help: "In auto mode, calls with a longer hard timeout run in the background.",
    },
    RoomField {
        key: "calls.report_after_minutes",
        section: "calls",
        label: "Report after minutes",
        kind: integer(0, None),
        applies: Applies::Live,
        default: DefaultValue::Integer(10),
        help: "Estimated minutes at which a job must leave a short vault-draft report.",
    },
    RoomField {
        key: "calls.notes",
        section: "calls",
        label: "Notes mode",
        kind: FieldKind::Choice(&["pointer", "brief", "none"]),
        applies: Applies::Live,
        default: DefaultValue::Text("pointer"),
        help: "How project notes are passed to called agents.",
    },
    RoomField {
        key: "calls.notes_path",
        section: "calls",
        label: "Notes path",
        kind: FieldKind::Text,
        applies: Applies::Live,
        default: DefaultValue::Text(""),
        help: "Relative path to the project notes file; empty discovers automatically.",
    },
    RoomField {
        key: "calls.reply_lines",
        section: "calls",
        label: "Reply line limit",
        kind: integer(0, None),
        applies: Applies::Live,
        default: DefaultValue::Integer(5),
        help: "Target maximum lines in an agent's reply.",
    },
    RoomField {
        key: "calls.session",
        section: "calls",
        label: "Session mode",
        kind: FieldKind::Choice(&["fresh", "continue"]),
        applies: Applies::Live,
        default: DefaultValue::Text("fresh"),
        help: "Start a fresh session per call or continue the previous one.",
    },
    RoomField {
        key: "calls.max_context",
        section: "calls",
        label: "Max context tokens",
        kind: integer(0, None),
        applies: Applies::Live,
        default: DefaultValue::Integer(120_000),
        help: "Context size where a continuing session rolls over.",
    },
    RoomField {
        key: "calls.on_max_context",
        section: "calls",
        label: "On max context",
        kind: FieldKind::Choice(&["fresh_summary", "compact"]),
        applies: Applies::Live,
        default: DefaultValue::Text("fresh_summary"),
        help: "What happens when a session reaches max_context.",
    },
    RoomField {
        key: "mcp.max_block",
        section: "mcp",
        label: "MCP max block",
        kind: FieldKind::Duration,
        applies: Applies::Restart,
        default: DefaultValue::None,
        help: "Optional limit on how long one MCP call blocks; empty for none.",
    },
    RoomField {
        key: "mcp.progress_chars",
        section: "mcp",
        label: "MCP progress characters",
        kind: integer(0, None),
        applies: Applies::Restart,
        default: DefaultValue::Integer(400),
        help: "Characters of agent progress returned by job_status.",
    },
    RoomField {
        key: "merge.review",
        section: "merge",
        label: "Job review",
        kind: FieldKind::Choice(&["none", "leader", "always"]),
        applies: Applies::Live,
        default: DefaultValue::Text("leader"),
        help: "Leader review before the merge queue: leader only for a job that left its declared files or commands, always for every change, or none.",
    },
    RoomField {
        key: "merge.approver",
        section: "merge",
        label: "Who approves",
        kind: FieldKind::Choice(&["any", "user"]),
        applies: Applies::Live,
        default: DefaultValue::Text("any"),
        help: "Who may approve a job that waits for review: any (the leader or the user) or only the user.",
    },
    RoomField {
        key: "merge.unanswered_review",
        section: "merge",
        label: "When nobody answers a review",
        kind: FieldKind::Choice(&["wait", "land", "park"]),
        applies: Applies::Live,
        default: DefaultValue::Text("wait"),
        help: "A job waiting for review that nobody answers: wait, land it tagged not reviewed, or park it and free its chair.",
    },
    RoomField {
        key: "merge.unanswered_after",
        section: "merge",
        label: "Unanswered after",
        kind: FieldKind::Duration,
        applies: Applies::Live,
        default: DefaultValue::None,
        help: "How long a review waits before land or park applies, such as 30m or 2h; empty applies it at once.",
    },
    RoomField {
        key: "merge.auto_review",
        section: "merge",
        label: "Automatic reviewer",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(false),
        help: "A cheap model of another provider reads the diff of a risky job (merge queue, vault, configuration, large) before you or the leader, and clears it or asks for a review. Security changes always wait for a review.",
    },
    RoomField {
        key: "merge.auto_review_agent",
        section: "merge",
        label: "Automatic reviewer agent",
        kind: FieldKind::Text,
        applies: Applies::Live,
        default: DefaultValue::Text(""),
        help: "Who reads for the automatic reviewer; empty picks the highest-weight agent of another provider.",
    },
    RoomField {
        key: "merge.auto_review_model",
        section: "merge",
        label: "Automatic reviewer model",
        kind: FieldKind::Text,
        applies: Applies::Live,
        default: DefaultValue::Text(""),
        help: "Model of the automatic reviewer agent; empty uses haiku for Claude, else its default.",
    },
    RoomField {
        key: "merge.on_conflict",
        section: "merge",
        label: "On merge conflict",
        kind: FieldKind::Choice(&["ask_leader", "same_agent", "resolver"]),
        applies: Applies::Live,
        default: DefaultValue::Text("ask_leader"),
        help: "How the merge queue handles conflicting worktree changes.",
    },
    RoomField {
        key: "merge.resolver_agent",
        section: "merge",
        label: "Conflict resolver agent",
        kind: FieldKind::Text,
        applies: Applies::Live,
        default: DefaultValue::Text(""),
        help: "Agent used when on_conflict is set to resolver.",
    },
    RoomField {
        key: "merge.land_when_dirty",
        section: "merge",
        label: "Land when dirty",
        kind: FieldKind::Choice(&["if_disjoint", "never"]),
        applies: Applies::Live,
        default: DefaultValue::Text("if_disjoint"),
        help: "Whether the merge queue lands commits while the main checkout has edits.",
    },
    RoomField {
        key: "merge.test_timeout",
        section: "merge",
        label: "Merge test timeout",
        kind: FieldKind::Duration,
        applies: Applies::Live,
        default: DefaultValue::Text("10m"),
        help: "Timeout per test command in the merge queue.",
    },
    RoomField {
        key: "merge.retry_failed_test",
        section: "merge",
        label: "Retry failed test",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(true),
        help: "Run a failing test command once more before parking the merge.",
    },
    RoomField {
        key: "merge.max_retests",
        section: "merge",
        label: "Max retests",
        kind: integer(0, None),
        applies: Applies::Live,
        default: DefaultValue::Integer(2),
        help: "Retest count when the main branch moves during testing.",
    },
    RoomField {
        key: "merge.excerpt_lines",
        section: "merge",
        label: "Failure excerpt lines",
        kind: integer(0, None),
        applies: Applies::Live,
        default: DefaultValue::Integer(40),
        help: "Lines of failing test output kept for the leader.",
    },
    RoomField {
        key: "merge.max_parallel_gates",
        section: "merge",
        label: "Parallel gates",
        kind: integer(1, None),
        applies: Applies::Live,
        default: DefaultValue::Integer(2),
        help: "Most gates that run at once, counting the integration checkout; a gate over the cap waits for a slot.",
    },
    RoomField {
        key: "merge.gate_test_threads",
        section: "merge",
        label: "Gate test threads",
        kind: integer(1, None),
        applies: Applies::Live,
        default: DefaultValue::None,
        help: "Optional thread limit for gate check commands; sets RUST_TEST_THREADS and CARGO_BUILD_JOBS when unset.",
    },
    RoomField {
        key: "merge.sandbox_tests",
        section: "merge",
        label: "Sandbox tests",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(true),
        help: "Run project tests inside the sandbox.",
    },
    RoomField {
        key: "merge.format",
        section: "merge",
        label: "Format commands",
        kind: FieldKind::StringList,
        applies: Applies::Live,
        default: DefaultValue::None,
        help: "Commands that format a job's own files in its checkout before they are committed; unset runs nothing.",
    },
    RoomField {
        key: "merge.skip_docs_tests",
        section: "merge",
        label: "Skip tests for documentation",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(false),
        help: "Land a change of only Markdown and docs/ pages without running tests. Off, it is tested like any other change.",
    },
    RoomField {
        key: "merge.batch",
        section: "merge",
        label: "Batch merges",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(false),
        help: "Test up to four queued jobs that fit together in one run and land them as one merge commit. Off, every job merges alone.",
    },
    RoomField {
        key: "merge.keep_awake",
        section: "merge",
        label: "Keep awake while merging",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(true),
        help: "Hold off idle sleep while the merge queue tests or lands a job (Linux and macOS). A suspend you ask for, the lid, low battery and shutdown still work.",
    },
    RoomField {
        key: "tests.command",
        section: "tests",
        label: "Test command",
        kind: FieldKind::Text,
        applies: Applies::Live,
        default: DefaultValue::Text(""),
        help: "Verification command for the workspace root.",
    },
    RoomField {
        key: "tests.always",
        section: "tests",
        label: "Always-tested folders",
        kind: FieldKind::StringList,
        applies: Applies::Live,
        default: DefaultValue::StringList(&[]),
        help: "Relative folders whose tests run on every change.",
    },
    RoomField {
        key: "tests.quick_timeout",
        section: "tests",
        label: "Quick check timeout",
        kind: FieldKind::Duration,
        applies: Applies::Live,
        default: DefaultValue::Text("120s"),
        help: "Time limit per quick check on the job checkout and merge candidate.",
    },
    RoomField {
        key: "check.enabled",
        section: "check",
        label: "Check enabled",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(false),
        help: "Resume the agent when the merge queue's [tests] commands fail.",
    },
    RoomField {
        key: "check.max_resumes",
        section: "check",
        label: "Check max resumes",
        kind: integer(0, None),
        applies: Applies::Live,
        default: DefaultValue::Integer(2),
        help: "Fix rounds resuming the agent after repeated check failures.",
    },
    RoomField {
        key: "check.stop_without_progress",
        section: "check",
        label: "Stop without progress",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(true),
        help: "Stop fixing when a round leaves the exact same failures.",
    },
    RoomField {
        key: "check.token_budget",
        section: "check",
        label: "Limit fix round tokens",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(true),
        help: "Stop fix rounds once they spend max(300k, half the first run) tokens.",
    },
    RoomField {
        key: "check.error_lines",
        section: "check",
        label: "Error lines per failure",
        kind: integer(1, None),
        applies: Applies::Live,
        default: DefaultValue::Integer(3),
        help: "Lines kept per failure in the check digest.",
    },
    RoomField {
        key: "leader.max_unread",
        section: "leader",
        label: "Max unread jobs",
        kind: integer(0, None),
        applies: Applies::Live,
        default: DefaultValue::Integer(0),
        help: "Finished unread jobs allowed before the leader starts another call; 0 for no limit.",
    },
    RoomField {
        key: "leader.card_read_minutes",
        section: "leader",
        label: "Agent card read window",
        kind: integer(0, None),
        applies: Applies::Live,
        default: DefaultValue::Integer(30),
        help: "A call to an agent is refused when the leader last read its card more than this many minutes ago; 0 turns the check off.",
    },
    RoomField {
        key: "leader.require_model_reason",
        section: "leader",
        label: "Require model override reason",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(true),
        help: "Require a reason when calling an agent with a model not marked direct.",
    },
    RoomField {
        key: "leader.view",
        section: "leader",
        label: "Leader view",
        kind: FieldKind::Choice(&["terminal", "chat"]),
        applies: Applies::Live,
        default: DefaultValue::None,
        help: "How this room's leader is shown; unset follows the app setting.",
    },
    RoomField {
        key: "posture.leader",
        section: "posture",
        label: "Leader account",
        kind: FieldKind::Text,
        applies: Applies::Restart,
        default: DefaultValue::Text(""),
        help: "Explicit leader account for this room; empty uses automatic detection.",
    },
    RoomField {
        key: "accounts.failover",
        section: "accounts",
        label: "Account failover",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(false),
        help: "Allow automatic retries to fall over to another account of the same service.",
    },
    RoomField {
        key: "lessons.max_lines",
        section: "lessons",
        label: "Lessons max lines",
        kind: integer(1, None),
        applies: Applies::Live,
        default: DefaultValue::Integer(100),
        help: "Lesson entries per agent before prompting a review.",
    },
    RoomField {
        key: "vault.wiki",
        section: "vault",
        label: "Wiki",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(true),
        help: "Keep wiki pages written for you; off, agent memory keeps working.",
    },
    RoomField {
        key: "vault.wiki_auto_update",
        section: "vault",
        label: "Update wiki after jobs",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(false),
        help: "With the wiki on, refresh the pages of the parts a landed job changed. Off by default because it spends quota.",
    },
    RoomField {
        key: "vault.wiki_agent",
        section: "vault",
        label: "Wiki agent",
        kind: FieldKind::Text,
        applies: Applies::Live,
        default: DefaultValue::Text(""),
        help: "Agent that writes the wiki pages; empty picks a cheap available agent.",
    },
    RoomField {
        key: "vault.wiki_model",
        section: "vault",
        label: "Wiki model",
        kind: FieldKind::Text,
        applies: Applies::Live,
        default: DefaultValue::Text(""),
        help: "Model the wiki agent writes with; empty leaves the agent's own default. Ignored without a wiki agent.",
    },
    RoomField {
        key: "vault.garden_agent",
        section: "vault",
        label: "Note agent",
        kind: FieldKind::Text,
        applies: Applies::Live,
        default: DefaultValue::Text(""),
        help: "Agent the app's note refresh calls first; empty leaves the choice to routing.",
    },
    RoomField {
        key: "vault.garden_model",
        section: "vault",
        label: "Note model",
        kind: FieldKind::Text,
        applies: Applies::Live,
        default: DefaultValue::Text(""),
        help: "Model the note agent writes with in the app's note refresh; empty leaves the agent's own default. Ignored without a note agent.",
    },
    RoomField {
        key: "vault.garden_daily_tokens",
        section: "vault",
        label: "Note tidying tokens per day",
        kind: integer(0, None),
        applies: Applies::Live,
        default: DefaultValue::Integer(0),
        help: "Tokens the jobs that tidy the notes may spend in a day; 0 turns tidying off.",
    },
    RoomField {
        key: "vault.critical_paths",
        section: "vault",
        label: "Notes always reviewed",
        kind: FieldKind::StringList,
        applies: Applies::Live,
        default: DefaultValue::StringList(&[]),
        help: "Folders of notes whose tidying is always reviewed.",
    },
    RoomField {
        key: "admission.enabled",
        section: "admission",
        label: "Wait for a free machine",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(true),
        help: "Make test and check commands wait for free memory and CPU, and agent jobs for free memory.",
    },
    RoomField {
        key: "admission.reserve_desktop_mb",
        section: "admission",
        label: "Memory kept for the desktop (MB)",
        kind: integer(0, None),
        applies: Applies::Live,
        default: DefaultValue::Integer(3072),
        help: "Memory in megabytes that commands leave free for your desktop.",
    },
    RoomField {
        key: "admission.max_cpu_pressure",
        section: "admission",
        label: "CPU pressure limit",
        kind: integer(0, Some(100)),
        applies: Applies::Live,
        default: DefaultValue::Integer(40),
        help: "A command waits while the machine's CPU pressure is above this percent.",
    },
    RoomField {
        key: "admission.max_mem_pressure",
        section: "admission",
        label: "Memory pressure limit",
        kind: integer(0, Some(100)),
        applies: Applies::Live,
        default: DefaultValue::Integer(10),
        help: "A command waits while the machine's memory pressure is above this percent.",
    },
    RoomField {
        key: "on_finish.channel",
        section: "on_finish",
        label: "Claude finish notices",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(true),
        help: "Tell a Claude Code leader when a background job finishes, so it does not poll.",
    },
    RoomField {
        key: "on_finish.report",
        section: "on_finish",
        label: "Report unread finishes",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(true),
        help: "Ask the leader to report unread finished jobs at the next interaction.",
    },
    RoomField {
        key: "on_finish.leave_after",
        section: "on_finish",
        label: "Leave after read (minutes)",
        kind: integer(0, None),
        applies: Applies::Live,
        default: DefaultValue::Integer(2),
        help: "Minutes a finished job stays on the status line after being read.",
    },
    RoomField {
        key: "on_finish.verbosity",
        section: "on_finish",
        label: "Job notice verbosity",
        kind: FieldKind::Choice(&["short", "normal", "full"]),
        applies: Applies::Live,
        default: DefaultValue::Text("normal"),
        help: "Detail level of background-job completion notices.",
    },
    RoomField {
        key: "statusline.dismiss",
        section: "statusline",
        label: "Status line dismiss mode",
        kind: FieldKind::Choice(&["auto", "leader"]),
        applies: Applies::Live,
        default: DefaultValue::Text("auto"),
        help: "Whether finished jobs leave automatically or via job_dismiss.",
    },
    RoomField {
        key: "statusline.quota",
        section: "statusline",
        label: "Show quota in status line",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(true),
        help: "Display the leader's quota readings on the status line.",
    },
    RoomField {
        key: "statusline.keep_prompts",
        section: "statusline",
        label: "Keep finished for prompts",
        kind: integer(0, None),
        applies: Applies::Live,
        default: DefaultValue::Integer(5),
        help: "User prompts a finished job stays visible in auto dismiss mode.",
    },
    RoomField {
        key: "statusline.keep_minutes",
        section: "statusline",
        label: "Keep finished for minutes",
        kind: integer(0, None),
        applies: Applies::Live,
        default: DefaultValue::Integer(15),
        help: "Minutes after the first prompt that a finished job stays visible.",
    },
    RoomField {
        key: "statusline.icons",
        section: "statusline",
        label: "Status line icons",
        kind: FieldKind::Choice(&["nerd", "text"]),
        applies: Applies::Live,
        default: DefaultValue::Text("text"),
        help: "Use plain text labels (the default) or Nerd Font glyphs.",
    },
    RoomField {
        key: "sandbox.home",
        section: "sandbox",
        label: "Sandbox home policy",
        kind: FieldKind::Choice(&["hide-secrets", "private", "real"]),
        applies: Applies::Restart,
        default: DefaultValue::Text("hide-secrets"),
        help: "How the sandbox handles the user's home directory.",
    },
    RoomField {
        key: "sandbox.hide",
        section: "sandbox",
        label: "Sandbox hidden paths",
        kind: FieldKind::StringList,
        applies: Applies::Restart,
        default: DefaultValue::StringList(&[]),
        help: "Extra paths masked inside the sandbox.",
    },
    RoomField {
        key: "protect.paths",
        section: "protect",
        label: "Protected paths",
        kind: FieldKind::StringList,
        applies: Applies::Restart,
        default: DefaultValue::StringList(&[".env*", "**/.env*"]),
        help: "Globs audited against edits by called agents.",
    },
    RoomField {
        key: crate::roles::SENIOR_SWITCH,
        section: "roles",
        label: "Senior role",
        kind: FieldKind::Bool,
        applies: Applies::Live,
        default: DefaultValue::Bool(crate::roles::SENIOR_DEFAULT),
        help: "Let called agents build and test with a shell. Off: a call that asks for it is \
               refused. On by default only on Linux, where the sandbox is tested end to end; on Windows and macOS it runs inside roomwrap once you turn it on. Only you can \
               change it; the leader never can.",
    },
];

/// The room settings on the Room tab's first sub-tab; every other one is advanced.
const COMMON: &[&str] = &[
    "room.chairs",
    "workspace.worktrees",
    "calls.mode",
    "calls.timeout",
    "calls.hard_timeout",
    "merge.review",
    "merge.approver",
    "merge.unanswered_review",
    "merge.auto_review",
    "tests.command",
    "check.enabled",
    "posture.leader",
    "accounts.failover",
    "vault.wiki",
    "vault.wiki_auto_update",
    crate::roles::SENIOR_SWITCH,
];

/// Whether the Settings window lists this `room.toml` key on the Room tab's Advanced sub-tab.
pub fn is_advanced(key: &str) -> bool {
    !COMMON.contains(&crate::roles::current_setting(key).as_ref())
}

/// Looks up one fixed room field by its dotted key.
pub fn room_field(key: &str) -> Option<&'static RoomField> {
    let key = crate::roles::current_setting(key);
    ROOM_FIELDS.iter().find(|field| field.key == key)
}

/// How a room setting compares with its profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldOrigin {
    /// Matches the profile (or roomia's default when unset in the profile).
    Profile,
    /// Differs from the profile in a fixed setting: shows `(custom)`.
    Custom,
    /// Differs from the profile in a setting marked `leader_may_change`: shows `(leader)`.
    Leader,
}

/// One profile field with its effective value, profile default, and custom state.
#[derive(Clone, Debug, PartialEq)]
pub struct RoomFieldValue {
    pub key: String,
    pub field: Option<&'static RoomField>,
    pub value: Option<toml::Value>,
    pub profile_default: Option<toml::Value>,
    pub custom: bool,
    pub origin: FieldOrigin,
    pub leader_may_change: bool,
}

fn flatten_room_table(table: &toml::Table) -> BTreeMap<String, toml::Value> {
    fn walk(
        table: &toml::Table,
        prefix: &mut Vec<String>,
        out: &mut BTreeMap<String, toml::Value>,
    ) {
        for (key, value) in table {
            prefix.push(key.clone());
            match value {
                toml::Value::Table(inner) => walk(inner, prefix, out),
                value => {
                    out.insert(prefix.join("."), value.clone());
                }
            }
            prefix.pop();
        }
    }

    let mut out = BTreeMap::new();
    walk(table, &mut Vec::new(), &mut out);
    if let Some(legacy) = out.remove("workspace") {
        out.entry("workspace.path".to_owned()).or_insert(legacy);
    }
    if let Some(switch) = out.remove("roles.senior.enabled") {
        out.insert(crate::roles::SENIOR_SWITCH.into(), switch);
    }
    out.retain(|key, _| key != "profile" && !key.starts_with("profile."));
    out
}

/// Lists every room field pre-filled from `profile` (for setup and new-room forms).
pub fn for_profile(profile: &Profile) -> Vec<RoomFieldValue> {
    let mut profile_values = flatten_room_table(profile.room_table());
    let mut rows = Vec::with_capacity(ROOM_FIELDS.len() + profile_values.len());
    for spec in ROOM_FIELDS {
        let value = profile_values
            .remove(spec.key)
            .or_else(|| spec.default_value());
        rows.push(RoomFieldValue {
            key: spec.key.to_owned(),
            field: Some(spec),
            value: value.clone(),
            profile_default: value,
            custom: false,
            origin: FieldOrigin::Profile,
            leader_may_change: profile.leader_may_change(spec.key),
        });
    }
    for (key, value) in profile_values {
        let leader_may_change = profile.leader_may_change(&key);
        rows.push(RoomFieldValue {
            key,
            field: None,
            value: Some(value.clone()),
            profile_default: Some(value),
            custom: false,
            origin: FieldOrigin::Profile,
            leader_may_change,
        });
    }
    rows
}

/// Lists every room field for an existing room, with its current value, profile default and
/// custom/leader marker.
pub fn for_room(
    room: &Path,
    profile: Option<&Profile>,
    account: impl Fn(&str) -> Result<Option<AccountDir>>,
) -> Result<Vec<RoomFieldValue>> {
    let text = read_file(room, RoomFile::Room)?;
    let document = RoomFile::Room
        .document(&text)
        .context("reading room.toml")?;
    let room_table: toml::Table =
        toml::from_str(&document.to_string()).context("reading room.toml")?;
    let mut actual = flatten_room_table(&room_table);
    let mut profile_values = profile
        .map(|profile| flatten_room_table(profile.room_table()))
        .unwrap_or_default();

    let (custom_keys, leader_keys) = match profile {
        Some(profile) => {
            let difference = custom::compare(room, profile, account)?;
            let custom_keys: BTreeSet<String> = difference
                .custom
                .iter()
                .filter(|setting| setting.path.first().map(String::as_str) != Some("routing"))
                .map(custom::Setting::name)
                .collect();
            let leader_keys: BTreeSet<String> = difference
                .leader
                .iter()
                .filter(|setting| setting.path.first().map(String::as_str) != Some("routing"))
                .map(custom::Setting::name)
                .collect();
            (custom_keys, leader_keys)
        }
        None => (BTreeSet::new(), BTreeSet::new()),
    };

    let origin_for = |key: &str| {
        if custom_keys.contains(key) {
            FieldOrigin::Custom
        } else if leader_keys.contains(key) {
            FieldOrigin::Leader
        } else {
            FieldOrigin::Profile
        }
    };

    let mut rows = Vec::with_capacity(ROOM_FIELDS.len() + actual.len() + profile_values.len());
    for spec in ROOM_FIELDS {
        let default_val = spec.default_value();
        let value = actual.remove(spec.key).or_else(|| default_val.clone());
        let profile_default = profile_values.remove(spec.key).or(default_val);
        let origin = origin_for(spec.key);
        rows.push(RoomFieldValue {
            key: spec.key.to_owned(),
            field: Some(spec),
            value,
            profile_default,
            custom: origin == FieldOrigin::Custom,
            origin,
            leader_may_change: profile.is_some_and(|profile| profile.leader_may_change(spec.key)),
        });
    }

    let extra_keys: BTreeSet<String> = actual
        .keys()
        .chain(profile_values.keys())
        .cloned()
        .collect();
    for key in extra_keys {
        let origin = origin_for(&key);
        let leader_may_change = profile.is_some_and(|profile| profile.leader_may_change(&key));
        rows.push(RoomFieldValue {
            value: actual.remove(&key),
            profile_default: profile_values.remove(&key),
            custom: origin == FieldOrigin::Custom,
            origin,
            leader_may_change,
            key,
            field: None,
        });
    }
    Ok(rows)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::profile::{STANDARD, Source};

    fn no_accounts(_: &str) -> Result<Option<AccountDir>> {
        Ok(None)
    }

    #[test]
    fn room_settings_show_quick_checks_as_configured() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config = "[tests]\nquick = ['style', {command = 'platform', folder = 'app'}]\nquick_timeout = '5s'";
        fs::write(dir.path().join("room.toml"), config)?;
        let table: toml::Table = toml::from_str(config)?;
        let rows = for_room(dir.path(), None, no_accounts)?;
        for name in ["quick", "quick_timeout"] {
            let key = format!("tests.{name}");
            let row = rows.iter().find(|row| row.key == key).unwrap();
            assert_eq!(row.value.as_ref(), table["tests"].get(name));
        }
        Ok(())
    }

    #[test]
    fn known_fields_have_unique_keys_and_valid_defaults() -> Result<()> {
        let mut seen = BTreeSet::new();
        for spec in ROOM_FIELDS {
            assert!(seen.insert(spec.key), "duplicate key {}", spec.key);
            assert!(room_field(spec.key).is_some());
            assert!(
                spec.key.starts_with(&format!("{}.", spec.section)),
                "{} does not match section {}",
                spec.key,
                spec.section
            );
            // Non-empty defaults must parse cleanly in a profile. No profile holds [admission].
            if let Some(value) = spec.default_value()
                && spec.section != "admission"
            {
                if spec.key == "calls.notes_path" && value == toml::Value::String(String::new()) {
                    continue;
                }
                crate::profile::setup::check_answer(spec.key, &value)
                    .with_context(|| format!("default for {}", spec.key))?;
            }
        }
        Ok(())
    }

    #[test]
    fn for_profile_overlays_profile_values_and_dynamic_keys() -> Result<()> {
        let profile = Profile::parse(
            "mine",
            Source::Builtin,
            r#"
leader_may_change = ["room.chairs"]
[room]
chairs = 6
[check]
enabled = true
max_resumes = 3
[limits.claude]
weekly_cap = 70
"#,
        )?;
        let rows = for_profile(&profile);
        let find = |key: &str| rows.iter().find(|row| row.key == key).unwrap();
        assert_eq!(find("room.chairs").value, Some(toml::Value::Integer(6)));
        assert!(find("room.chairs").leader_may_change);
        assert!(!find("room.chairs").custom);
        assert_eq!(
            find("check.enabled").value,
            Some(toml::Value::Boolean(true))
        );
        assert_eq!(
            find("check.max_resumes").value,
            Some(toml::Value::Integer(3))
        );
        assert_eq!(
            find("workspace.path").value,
            Some(toml::Value::String(".".into()))
        );
        let limit = find("limits.claude.weekly_cap");
        assert!(limit.field.is_none());
        assert_eq!(limit.value, Some(toml::Value::Integer(70)));
        assert_eq!(limit.profile_default, Some(toml::Value::Integer(70)));
        Ok(())
    }

    #[test]
    fn for_room_marks_custom_leader_and_matching_legacy_workspace() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project = dir.path().join("project");
        let room_dir = project.join(".roomia");
        fs::create_dir_all(&room_dir)?;
        let profile = Profile::parse(
            "mine",
            Source::Builtin,
            "leader_may_change = [\"room.chairs\"]\n[room]\nchairs = 2\n[calls]\nreport_after_minutes = 10\n",
        )?;
        let rendered = profile.render(&room_dir, no_accounts)?;
        let project_abs = roomia_platform::fs::canonicalize(&project)?;
        fs::write(
            room_dir.join("room.toml"),
            format!(
                "workspace = {:?}\n{}\n[tests]\ncommand = \"cargo test\"\n[limits.claude]\nweekly_cap = 50\n",
                project_abs,
                rendered
                    .room
                    .replace("chairs = 2", "chairs = 5")
                    .replace("report_after_minutes = 10", "report_after_minutes = 5")
            ),
        )?;
        fs::write(room_dir.join("routing.toml"), &rendered.routing)?;

        let rows = for_room(&room_dir, Some(&profile), no_accounts)?;
        let find = |key: &str| rows.iter().find(|row| row.key == key).unwrap();

        // Legacy absolute workspace equal to the project is not marked custom.
        let ws = find("workspace.path");
        assert!(!ws.custom);
        assert_eq!(ws.origin, FieldOrigin::Profile);
        assert_eq!(ws.profile_default, Some(toml::Value::String(".".into())));

        // Marked setting changed by the leader shows FieldOrigin::Leader, not custom.
        let chairs = find("room.chairs");
        assert_eq!(chairs.value, Some(toml::Value::Integer(5)));
        assert_eq!(chairs.profile_default, Some(toml::Value::Integer(2)));
        assert!(!chairs.custom);
        assert_eq!(chairs.origin, FieldOrigin::Leader);
        assert!(chairs.leader_may_change);

        let report_after = find("calls.report_after_minutes");
        assert_eq!(report_after.value, Some(toml::Value::Integer(5)));
        assert_eq!(report_after.profile_default, Some(toml::Value::Integer(10)));
        assert!(report_after.custom);
        assert_eq!(report_after.origin, FieldOrigin::Custom);

        // Settings the room owns (tests, room quota limits) are never custom.
        let tests = find("tests.command");
        assert_eq!(tests.value, Some(toml::Value::String("cargo test".into())));
        assert_eq!(
            tests.profile_default,
            Some(toml::Value::String(String::new()))
        );
        assert!(!tests.custom);
        assert_eq!(tests.origin, FieldOrigin::Profile);

        let limit = find("limits.claude.weekly_cap");
        assert_eq!(limit.value, Some(toml::Value::Integer(50)));
        assert_eq!(limit.profile_default, None);
        assert!(!limit.custom);

        // Room with standard profile and no profile pointer still lists fields cleanly.
        let standard = Profile::load(STANDARD)?;
        let defaults = for_profile(&standard);
        assert_eq!(
            defaults
                .iter()
                .find(|row| row.key == "check.error_lines")
                .unwrap()
                .value,
            Some(toml::Value::Integer(3))
        );
        let no_profile = for_room(&room_dir, None, no_accounts)?;
        assert!(no_profile.iter().all(|row| !row.custom));
        Ok(())
    }
}
