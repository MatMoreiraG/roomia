use super::*;

pub const THEME_FILE: &str = "theme.toml";
pub const HARDWARE_FILE: &str = "hardware.toml";
pub const ROUTING_FILE: &str = "routing.toml";

/// What a row holds, and so which control edits it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RowKind {
    Toggle,
    Choice(&'static [&'static str]),
    ThemeFile,
    Whole,
    Decimal,
    Text,
    /// Words or colours separated by commas.
    List,
}

/// One setting as the view shows it.
#[derive(Clone, Copy, Debug)]
pub struct Row {
    pub key: &'static str,
    pub label: &'static str,
    pub kind: RowKind,
    /// Takes effect at the next start of the app.
    pub restart: bool,
    pub help: &'static str,
    pub advanced: bool,
    pub default: &'static str,
    /// The unit after a number (`ms`, `s`...).
    pub unit: &'static str,
}

const fn row(
    key: &'static str,
    label: &'static str,
    kind: RowKind,
    help: &'static str,
    default: &'static str,
) -> Row {
    Row {
        key,
        label,
        kind,
        restart: false,
        help,
        advanced: false,
        default,
        unit: "",
    }
}

impl Row {
    const fn advanced(mut self) -> Self {
        self.advanced = true;
        self
    }
}

/// The decimal keys of settings.json, which [`FIELDS`] cannot describe. All are advanced.
pub const DECIMAL_ROWS: &[Row] = &[
    row(
        "posture.tight_used",
        "Tight quota threshold",
        RowKind::Decimal,
        "Percent of a quota used from which an account is tight.",
        "80",
    )
    .advanced(),
    row(
        "posture.ahead_of_pace",
        "Ahead of pace margin",
        RowKind::Decimal,
        "Percent points of use above the even pace at which an account is tight.",
        "20",
    )
    .advanced(),
    row(
        "posture.spare_left",
        "Spare quota threshold",
        RowKind::Decimal,
        "Percent of a quota left from which it counts as spare.",
        "30",
    )
    .advanced(),
    row(
        "posture.spare_within",
        "Spare window share",
        RowKind::Decimal,
        "0 to 1: how close to its reset a window must be for what is left to count as spare.",
        "0.15",
    )
    .advanced(),
    row(
        "posture.avoid_used",
        "Avoid account threshold",
        RowKind::Decimal,
        "Percent of a quota used from which an account is avoided.",
        "90",
    )
    .advanced(),
    row(
        "statusline.keep_minutes",
        "Keep finished for minutes",
        RowKind::Decimal,
        "Minutes after the first prompt that a finished job stays on the status line.",
        "15",
    )
    .advanced(),
    row(
        "statusline.leader_grace",
        "Leader dismiss grace minutes",
        RowKind::Decimal,
        "Minutes a finished job waits for the leader to dismiss it before it leaves anyway.",
        "120",
    )
    .advanced(),
    row(
        "on_finish.leave_after",
        "Leave after read minutes",
        RowKind::Decimal,
        "Minutes a finished job stays on the status line after being read.",
        "2",
    )
    .advanced(),
];

/// The logo styles an `icons.AGENT` row offers.
pub const ICON_STYLES: [&str; 2] = ["cli", "ai"];

/// The agents the Agent icons row sets together: one `icons.AGENT` key of the theme file each.
/// A theme file may still give one agent another style (or an agent not listed here one at all).
pub const ICON_AGENTS: [&str; 10] = [
    "claude", "claude2", "claude3", "codex", "agy", "opencode", "copilot", "cursor", "devin",
    "local",
];

/// The Appearance row that sets every agent's icon style together. It is not a key of the theme
/// file: a write puts the same style on each `icons.AGENT` key, and a Reset removes them.
pub const ICONS_KEY: &str = "icons";

/// The Appearance page: the theme chooser and the common keys of the chosen file.
pub const APPEARANCE: &[Row] = &[
    row(
        THEME_FILE_KEY,
        "Theme file",
        RowKind::ThemeFile,
        "Choose a TOML file from the themes folder in the Roomia config folder.",
        "(empty)",
    ),
    row(
        "layout.sidebar_open",
        "Sidebar open",
        RowKind::Toggle,
        "At start, and whenever this changes. The sidebar button still hides it for the session.",
        "true",
    ),
    row(
        "layout.sidebar_side",
        "Sidebar side",
        RowKind::Choice(&["left", "right"]),
        "Side of the room sidebar.",
        "left",
    ),
    row(
        "layout.tabs",
        "Room tabs",
        RowKind::List,
        "In order, separated by commas: leader, jobs, memory, project. A tab left out is hidden.",
        "leader, jobs, memory, project",
    ),
    row(
        "layout.top_cards",
        "Cards above the leader",
        RowKind::List,
        "In order: merge_queue, switch_leader (the pane-head menu). Left out is hidden.",
        "merge_queue, switch_leader",
    )
    .advanced(),
    row(
        "layout.quota_card",
        "Quota card",
        RowKind::Toggle,
        "Show the quota card in the sidebar.",
        "true",
    ),
    row(
        "layout.memory_list_open",
        "Memory note list",
        RowKind::Toggle,
        "The list of notes beside the Memory tab. Its button there saves this too.",
        "true",
    ),
    row(
        "layout.jobs_panel",
        "Jobs detail panel side",
        RowKind::Choice(&["right", "left"]),
        "Side of the Jobs detail panel.",
        "right",
    ),
    row(
        "motion.chair_marquee",
        "Scroll long chair lines",
        RowKind::Toggle,
        "Scroll chair lines that are too long to fit.",
        "true",
    ),
    row(
        "layout.project_blame",
        "Project file blame",
        RowKind::Toggle,
        "Open text files in the Project tab in Blame mode.",
        "false",
    )
    .advanced(),
    row(
        "graph.lens",
        "Memory graph lens",
        RowKind::Decimal,
        "0 to 1: how much the middle of the graph looks bigger than the corners. 0 is off.",
        "0.6",
    )
    .advanced(),
    row(
        "graph.density",
        "Memory graph detail",
        RowKind::Choice(&["auto", "light", "medium", "high", "max"]),
        "How much the graph draws and simulates. Auto starts at high and steps down while frames are slow.",
        "auto",
    ),
    row(
        "transparency.enabled",
        "See-through window",
        RowKind::Toggle,
        "Allow the window to be see-through where the desktop supports it.",
        "false",
    ),
    row(
        "transparency.opacity",
        "Window opacity",
        RowKind::Decimal,
        "0 to 1, used when see-through is on.",
        "0.88",
    ),
    row(
        ICONS_KEY,
        "Agent icons",
        RowKind::Choice(&ICON_STYLES),
        "One style for every agent's icon. cli: the logo of the CLI tool. ai: the logo of the AI itself. Unset, each agent keeps its default. A theme file can still give one agent its own style (icons.AGENT).",
        "the agent’s built-in style",
    ),
    row(
        "terminal.font_size",
        "Terminal font size",
        RowKind::Decimal,
        "Terminal text size.",
        "14",
    ),
    row(
        "terminal.cursor_shape",
        "Terminal cursor shape",
        RowKind::Choice(&["beam", "block", "underline"]),
        "Used while the program has not set its own.",
        "beam",
    ),
    Row {
        key: "sizes.window_width",
        label: "Window width",
        kind: RowKind::Decimal,
        restart: true,
        help: "Initial window width in pixels.",
        default: "1440",
        advanced: false,
        unit: "px",
    },
    Row {
        key: "sizes.window_height",
        label: "Window height",
        kind: RowKind::Decimal,
        restart: true,
        help: "Initial window height in pixels.",
        default: "900",
        advanced: false,
        unit: "px",
    },
];

/// The level choices a Performance page `level` row offers.
pub const LEVELS: &[&str] = &["auto", "light", "medium", "high", "max"];

/// The levels `[auto] floor` and `ceiling` take.
const PRESETS: &[&str] = &["light", "medium", "high", "max"];

/// The Performance page: `level` of hardware.toml, then the knobs pinned under `[custom]`.
/// A row's key is the file's dotted path, so `custom.*` rows write into `[custom]`.
pub const PERFORMANCE: &[Row] = &[
    row(
        "level",
        "Level",
        RowKind::Choice(LEVELS),
        "auto bounds the pick between [auto] floor and ceiling; a level picks its preset. \
         [custom] pins single knobs on top.",
        "auto",
    ),
    row(
        "auto.floor",
        "Lowest automatic level",
        RowKind::Choice(PRESETS),
        "auto never picks a level below this one.",
        "light",
    )
    .advanced(),
    row(
        "auto.ceiling",
        "Highest automatic level",
        RowKind::Choice(PRESETS),
        "auto never picks a level above this one.",
        "high",
    )
    .advanced(),
    row(
        "custom.graph.label_limit",
        "Graph label limit",
        RowKind::Whole,
        "Labels drawn on the memory graph.",
        "the level's value",
    )
    .advanced(),
    row(
        "custom.graph.shadow_limit",
        "Graph shadow limit",
        RowKind::Whole,
        "Edges that get a shadow on the memory graph.",
        "the level's value",
    )
    .advanced(),
    row(
        "custom.motion.animations",
        "Animations",
        RowKind::Toggle,
        "Motion in the window.",
        "the level's value",
    ),
    row(
        "custom.effects.shadows",
        "Shadow style",
        RowKind::Choice(&["flat", "soft", "full"]),
        "Shadow style used in the window.",
        "the level's value",
    ),
    row(
        "custom.live.poll_scale",
        "Live poll scale",
        RowKind::Decimal,
        "Multiplier on the live poll intervals; lower polls more often.",
        "the level's value",
    )
    .advanced(),
    row(
        "custom.terminal.scrollback",
        "Terminal scrollback",
        RowKind::Whole,
        "Lines kept per leader terminal.",
        "the level's value",
    ),
    row(
        "custom.memory.body_cache",
        "Memory body cache",
        RowKind::Whole,
        "Note bodies kept in memory.",
        "the level's value",
    )
    .advanced(),
    row(
        "custom.build.scratch",
        "Build scratch",
        RowKind::Choice(BUILD_SCRATCH_CHOICES),
        "Where agents build: disk uses each tool's own folder in the checkout or home; ram \
         points the build folders at a size-capped RAM folder in the job sandbox.",
        "disk",
    ),
    row(
        "custom.build.scratch_ram_mb",
        "Build scratch RAM cap",
        RowKind::Whole,
        "Megabytes the RAM build scratch may hold when build scratch is ram.",
        "4096",
    )
    .advanced(),
];

/// The values of the `build.scratch` row.
pub const BUILD_SCRATCH_CHOICES: &[&str] = &["disk", "ram"];

/// Where a job sandbox puts build output, from `[custom.build]` of hardware.toml.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BuildScratch {
    /// Each toolchain keeps its own default folder in the checkout or home.
    #[default]
    Disk,
    /// A RAM folder in the sandbox, capped at this many megabytes.
    Ram(u64),
}

/// The default of `custom.build.scratch_ram_mb`.
pub const BUILD_SCRATCH_RAM_MB: u64 = 4096;

impl BuildScratch {
    /// Reads `[custom.build]` of a hardware.toml text; anything missing or invalid is `disk`
    /// (and 4096 MB for the cap).
    pub fn parse(text: &str) -> Self {
        let Ok(table) = toml::from_str::<toml::Table>(text) else {
            return Self::Disk;
        };
        let build = table
            .get("custom")
            .and_then(toml::Value::as_table)
            .and_then(|custom| custom.get("build"))
            .and_then(toml::Value::as_table);
        let get = |key: &str| build.and_then(|build| build.get(key));
        match get("scratch").and_then(toml::Value::as_str).map(str::trim) {
            Some(mode) if mode.eq_ignore_ascii_case("ram") => Self::Ram(
                get("scratch_ram_mb")
                    .and_then(toml::Value::as_integer)
                    .and_then(|mb| u64::try_from(mb).ok())
                    .filter(|mb| *mb > 0)
                    .unwrap_or(BUILD_SCRATCH_RAM_MB),
            ),
            _ => Self::Disk,
        }
    }

    /// The setting in the roomia config folder of `home`. A file that cannot be used is named
    /// on stderr.
    pub fn load(home: &Path) -> Self {
        let (scratch, warning) = Self::load_file(&config_dir_for(home).join(HARDWARE_FILE));
        if let Some(warning) = warning {
            eprintln!("{warning}");
        }
        scratch
    }

    /// The setting in the file at `path`, and why the file was ignored, if it was. A missing
    /// file is not a problem.
    fn load_file(path: &Path) -> (Self, Option<String>) {
        let problem = match std::fs::read_to_string(path) {
            Ok(text) => match toml::from_str::<toml::Table>(&text) {
                Ok(_) => return (Self::parse(&text), None),
                Err(error) => error.to_string(),
            },
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return (Self::Disk, None);
            }
            Err(error) => error.to_string(),
        };
        let warning = format!(
            "{}: file ignored, build output stays on disk: {problem}",
            path.display()
        );
        (Self::Disk, Some(warning))
    }
}

const ASK_HELP: &str = "From this usage a leader's call needs approval. A standing policy for the \
    account decides, or the user has 60 s to answer. Silence refuses the call. Unattended work is not started.";
const CAP_HELP: &str = "Stop at this usage. No approval passes it.";

pub const BUDGET_FIELDS: &[Row] = &[
    row(
        "five_hour_ask",
        "5 h ask",
        RowKind::Whole,
        ASK_HELP,
        "unset",
    ),
    row(
        "five_hour_cap",
        "5 h cap",
        RowKind::Whole,
        CAP_HELP,
        "unset",
    ),
    row(
        "weekly_ask",
        "Weekly ask",
        RowKind::Whole,
        ASK_HELP,
        "unset",
    ),
    row(
        "weekly_cap",
        "Weekly cap",
        RowKind::Whole,
        CAP_HELP,
        "unset",
    ),
];

const fn above_row(key: &'static str, label: &'static str, help: &'static str) -> Row {
    row(key, label, RowKind::Choice(ABOVE_WORDS), help, "ask")
}

/// The per-agent `above_default` rows.
pub const ABOVE_DEFAULT_FIELDS: &[Row] = &[
    above_row(
        "above_default.role",
        "Role above the highest",
        "A role above the agent's highest role: ask opens an approval card (the default mode), deny refuses it, reason lets it run when role_reason is written.",
    ),
    above_row(
        "above_default.caps",
        "Time limit above the role's",
        "A timeout above the role's time limit: ask opens an approval card (the default mode), deny refuses it, reason lets it run when caps_reason is written.",
    ),
];

pub const ROUTING_FIELDS: &[Row] = &[
    row(
        "enabled",
        "Enabled",
        RowKind::Toggle,
        "Include this agent in auto routing.",
        "true",
    ),
    row(
        "weight",
        "Weight",
        RowKind::Whole,
        "Higher weights rank first.",
        "the adapter's weight",
    )
    .advanced(),
    row(
        "sandbox",
        "Sandbox",
        RowKind::Choice(&["required", "best-effort", "off"]),
        "Sandbox mode for this agent.",
        "inherited",
    ),
    row(
        "limits.five_hour",
        "5 h routing cap",
        RowKind::Whole,
        "Room-level 5 h usage cap for this account.",
        "\"none\"",
    )
    .advanced(),
    row(
        "limits.weekly",
        "Weekly routing cap",
        RowKind::Whole,
        "Room-level weekly usage cap for this account.",
        "\"none\"",
    )
    .advanced(),
    row(
        "plan",
        "Plan",
        RowKind::Choice(&[
            "auto",
            "free",
            "pro",
            "pro+",
            "max",
            "business",
            "enterprise",
            "custom",
        ]),
        "GitHub Copilot plan.",
        "auto",
    ),
    row(
        "monthly_cap",
        "Monthly cap",
        RowKind::Decimal,
        "Monthly AI credits.",
        "the plan’s value",
    ),
    row(
        "pace_credits",
        "Credit pace",
        RowKind::Decimal,
        "AI credits per day.",
        "9.6",
    ),
    row(
        "overage",
        "Overage",
        RowKind::Toggle,
        "Continue counting usage past 100%.",
        "false",
    ),
    row(
        "backend",
        "Backend",
        RowKind::Choice(&["llamacpp", "lmstudio"]),
        "Local model server backend.",
        "llamacpp",
    ),
    row(
        "url",
        "Server URL",
        RowKind::Text,
        "Base URL of an OpenAI-compatible server, such as http://127.0.0.1:1234. Leave it unset to detect LM Studio on port 1234, then llama-server on 8080 and 8085.",
        "(detect)",
    ),
    row(
        "power",
        "Power",
        RowKind::Choice(&["battery_pauses", "always"]),
        "battery_pauses makes the local agent unavailable while the machine runs on battery; always ignores power.",
        "battery_pauses",
    ),
    row(
        "routes",
        "Routes",
        RowKind::List,
        "Kinds of work sent to this agent.",
        "[]",
    ),
    row(
        "models",
        "Allowed models",
        RowKind::Text,
        "Restrict the models a call may use to this list.",
        "\"any\"",
    )
    .advanced(),
    row(
        "args",
        "Extra arguments",
        RowKind::Text,
        "Pass additional CLI arguments to this agent.",
        "[]",
    )
    .advanced(),
    row(
        "effort",
        "Effort",
        RowKind::Text,
        "Set the routing agent’s default reasoning effort.",
        "unset",
    ),
    row(
        "chairs",
        "Chairs",
        RowKind::Whole,
        "Limit how many chairs this agent can use.",
        "unset",
    ),
    row(
        "role",
        "Role",
        RowKind::Text,
        "Set the agent’s highest role to intern, junior or senior.",
        "the adapter’s value",
    ),
    row(
        "workspace",
        "Workspace lock",
        RowKind::Choice(&["exclusive", "shared"]),
        "Choose shared or exclusive workspace access.",
        "the room’s lock policy",
    ),
    row(
        "timeout",
        "Idle timeout",
        RowKind::Text,
        "Set the idle timeout for a call.",
        "the room's [calls] setting",
    ),
    row(
        "hard_timeout",
        "Hard timeout",
        RowKind::Text,
        "Set the hard timeout for a call.",
        "the room's [calls] setting",
    ),
    row(
        "mode",
        "Call mode",
        RowKind::Choice(&["sync", "background", "auto"]),
        "Choose how a call runs.",
        "the room's [calls] setting",
    ),
    row(
        "session",
        "Session",
        RowKind::Choice(&["inherit", "fresh", "continue"]),
        "Choose whether a call continues the previous session.",
        "the room's [calls] setting",
    )
    .advanced(),
    row(
        "max_context",
        "Maximum context",
        RowKind::Whole,
        "Set the context threshold for starting a new session or compacting.",
        "the room's [calls] setting",
    )
    .advanced(),
    row(
        "on_max_context",
        "At maximum context",
        RowKind::Choice(&["fresh_summary", "compact"]),
        "Choose what happens at the context threshold.",
        "the room's [calls] setting",
    )
    .advanced(),
    row(
        "notes",
        "Notes mode",
        RowKind::Choice(&["pointer", "brief", "none"]),
        "Choose how memory notes are included in the prompt.",
        "the room's [calls] setting",
    ),
    row(
        "reply_lines",
        "Reply lines",
        RowKind::Whole,
        "Set the line count for the call’s final report.",
        "the room's [calls] setting",
    )
    .advanced(),
    row(
        "icon",
        "Status line icon",
        RowKind::Text,
        "Set the agent’s icon in the status line.",
        "the adapter’s value",
    ),
    row(
        "label",
        "Label",
        RowKind::Text,
        "Set the display label for the agent.",
        "the agent name",
    ),
    row(
        "adapter",
        "Adapter",
        RowKind::Text,
        "Select the adapter a named routing instance uses.",
        "the agent name",
    )
    .advanced(),
    row(
        "config_dir",
        "Account directory",
        RowKind::Text,
        "Set the named instance’s login directory.",
        "the adapter’s default login directory",
    )
    .advanced(),
    row(
        "allow_connected_apps",
        "Connected apps",
        RowKind::Toggle,
        "Lets a read-only call use the logged-in account's connected apps and account-level MCP tools, which can send room content to outside services.",
        "false",
    )
    .advanced(),
    row(
        "conversation",
        "Conversation mode",
        RowKind::Toggle,
        "Allow a declared back-and-forth conversation between the leader and this agent.",
        "false",
    )
    .advanced(),
    row(
        "conversation_round_trips",
        "Conversation round trips",
        RowKind::Whole,
        "Maximum leader-and-agent round trips allowed in a conversation (1 to 200).",
        "8",
    )
    .advanced(),
    row(
        "conversation_on_limit",
        "At conversation limit",
        RowKind::Choice(&["cancel", "ask"]),
        "What happens when a conversation reaches its round-trip limit: cancel, or ask for approval per extra round trip.",
        "cancel",
    )
    .advanced(),
];

/// The Debug tab's rows: one section, "Debug options". Every future debug switch is a row here
/// and a field of the app theme.
pub const DEBUG_FIELDS: &[Row] = &[row(
    "debug.fps_overlay",
    "Show FPS overlay",
    RowKind::Toggle,
    "Draw timings in the bottom right corner. The app draws on demand, so 0 renders/s while idle is right. Also: ROOMIA_FPS=1 at start, Ctrl+Shift+F while using.",
        "false",
    ).advanced()];

/// One line of `roomia settings list`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub file: &'static str,
    pub key: String,
    pub advanced: bool,
    pub default: String,
    pub help: String,
}

/// The first sentence of a help text, as one line.
fn one_line(help: &str) -> String {
    let end = help
        .match_indices(". ")
        .next()
        .map_or(help.len(), |(at, _)| at + 1);
    help[..end].trim().to_owned()
}

fn default_text(value: Option<Value>) -> String {
    match value {
        Some(Value::String(text)) if text.is_empty() => "(empty)".into(),
        Some(Value::String(text)) => text,
        Some(other) => other.to_string(),
        None => String::new(),
    }
}

/// Settings window keys, using placeholders for per-account and per-agent entries.
pub fn listing(all: bool) -> Vec<Listed> {
    let mut rows: Vec<Listed> = FIELDS
        .iter()
        .map(|field| Listed {
            file: FILE_NAME,
            key: field.key.to_owned(),
            advanced: field.advanced,
            default: default_text(Settings::default_value(field.key)),
            help: one_line(field.help),
        })
        .collect();
    rows.extend(
        [
            (FILE_NAME, DECIMAL_ROWS),
            (FILE_NAME, ABOVE_DEFAULT_FIELDS),
            (THEME_FILE, APPEARANCE),
            (THEME_FILE, DEBUG_FIELDS),
            (HARDWARE_FILE, PERFORMANCE),
            (ROUTING_FILE, ROUTING_FIELDS),
            ("budgets.toml", BUDGET_FIELDS),
        ]
        .into_iter()
        .flat_map(|(file, fields)| {
            fields
                .iter()
                .filter(|field| field.key != THEME_FILE_KEY)
                .map(move |field| Listed {
                    file,
                    key: match file {
                        FILE_NAME => field.key.replace("above_default.", "above_default.AGENT."),
                        THEME_FILE if field.key == ICONS_KEY => "icons.AGENT".to_owned(),
                        "budgets.toml" => format!("ACCOUNT.{}", field.key),
                        _ => field.key.to_owned(),
                    },
                    advanced: field.advanced,
                    default: field.default.to_owned(),
                    help: one_line(field.help),
                })
        }),
    );
    rows.extend(
        crate::profile::fields::ROOM_FIELDS
            .iter()
            .map(|field| Listed {
                file: "room.toml",
                key: field.key.to_owned(),
                advanced: crate::profile::fields::is_advanced(field.key),
                default: field.default.listing_text(),
                help: one_line(field.help),
            }),
    );
    if !all {
        rows.retain(|row| !row.advanced);
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_broken_hardware_file_keeps_build_output_on_disk_and_is_named() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(HARDWARE_FILE);
        assert_eq!(BuildScratch::load_file(&path), (BuildScratch::Disk, None));
        std::fs::write(&path, "[custom.build\nscratch = \"ram\"\n").unwrap();
        let (scratch, warning) = BuildScratch::load_file(&path);
        assert_eq!(scratch, BuildScratch::Disk);
        let warning = warning.unwrap();
        assert!(warning.contains(&path.display().to_string()), "{warning}");
    }

    #[test]
    fn build_scratch_defaults_to_disk_and_reads_the_ram_cap() {
        assert_eq!(BuildScratch::parse(""), BuildScratch::Disk);
        assert_eq!(BuildScratch::parse("level = \"high\""), BuildScratch::Disk);
        assert_eq!(BuildScratch::parse("not toml ["), BuildScratch::Disk);
        assert_eq!(
            BuildScratch::parse("[custom.build]\nscratch = \"disk\"\nscratch_ram_mb = 10\n"),
            BuildScratch::Disk
        );
        assert_eq!(
            BuildScratch::parse("[custom.build]\nscratch = \"bogus\"\n"),
            BuildScratch::Disk
        );
        assert_eq!(
            BuildScratch::parse("[custom.build]\nscratch = \"ram\"\n"),
            BuildScratch::Ram(BUILD_SCRATCH_RAM_MB)
        );
        assert_eq!(
            BuildScratch::parse("[custom.build]\nscratch = \"ram\"\nscratch_ram_mb = 512\n"),
            BuildScratch::Ram(512)
        );
        assert_eq!(
            BuildScratch::parse("[custom.build]\nscratch = \"ram\"\nscratch_ram_mb = -1\n"),
            BuildScratch::Ram(BUILD_SCRATCH_RAM_MB)
        );
        assert_eq!(
            BuildScratch::parse("custom.build.scratch = \"ram\"\n"),
            BuildScratch::Ram(BUILD_SCRATCH_RAM_MB)
        );
        let row = PERFORMANCE
            .iter()
            .find(|row| row.key == "custom.build.scratch")
            .unwrap();
        assert_eq!(row.default, "disk");
        assert_eq!(row.kind, RowKind::Choice(&["disk", "ram"]));
    }

    #[test]
    fn the_keys_few_people_change_are_advanced() {
        assert!(field("poll.room_ms").unwrap().advanced);
        assert!(field("poll.registry_ms").unwrap().advanced);
        assert!(field("poll.wake_ms").unwrap().advanced);
        assert!(field("close.confirm_running").is_some_and(|field| !field.advanced));
    }

    #[test]
    fn the_listing_marks_advanced_keys_with_their_defaults() {
        let default = listing(false);
        assert!(default.iter().all(|row| !row.advanced));
        assert!(default.iter().any(|row| row.key == "startup.tab"));
        assert!(default.iter().all(|row| row.key != "poll.room_ms"));
        let all = listing(true);
        let room = all.iter().find(|row| row.key == "poll.room_ms").unwrap();
        assert!(room.advanced);
        assert_eq!(room.default, "1000");
        assert!(!room.help.is_empty() && !room.help.contains('\n'));
        let wake = all.iter().find(|row| row.key == "poll.wake_ms").unwrap();
        assert!(wake.advanced);
        assert_eq!(wake.default, "1000");
        assert!(!wake.help.is_empty() && !wake.help.contains('\n'));
        let binary = all.iter().find(|row| row.key == "roomia_binary").unwrap();
        assert_eq!(binary.default, "(empty)");
        for key in [
            "debug.fps_overlay",
            "custom.graph.label_limit",
            "args",
            "limits.weekly",
        ] {
            assert!(
                all.iter().any(|row| row.key == key && row.advanced),
                "{key}"
            );
        }
        assert!(
            all.iter()
                .any(|row| row.key == "graph.lens" && row.advanced)
        );
        assert!(
            all.iter()
                .any(|row| row.key == "layout.tabs" && !row.advanced)
        );
    }
}
