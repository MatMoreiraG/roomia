use super::*;

/// What a setting holds, and so which control edits it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Bool,
    /// A whole number in `min..=max`, in `unit`.
    Number {
        min: u64,
        max: u64,
        unit: &'static str,
    },
    /// One of the listed words.
    Choice(&'static [&'static str]),
    Text,
}

/// When a change takes effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applies {
    Live,
    /// At the next start of the app.
    Restart,
}

/// One row of the General tab.
#[derive(Clone, Copy, Debug)]
pub struct Field {
    /// The dotted key: `poll.room_ms` is `{"poll": {"room_ms": ...}}`.
    pub key: &'static str,
    pub label: &'static str,
    pub kind: Kind,
    pub applies: Applies,
    pub help: &'static str,
    /// Listed on the tab's Advanced sub-tab of the Settings window: only a few people change it.
    pub advanced: bool,
}

const fn number(min: u64, max: u64, unit: &'static str) -> Kind {
    Kind::Number { min, max, unit }
}

/// The file's scalar settings, in display order.
pub const FIELDS: &[Field] = &[
    Field {
        key: "language",
        label: "Language",
        kind: Kind::Choice(roomia_i18n::CODES),
        applies: Applies::Live,
        help: "Choose the interface language. English (en) is the default; a text without a translation is shown in English.",
        advanced: false,
    },
    Field {
        key: THEME_FILE_KEY,
        label: "Theme file",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "Choose a TOML file from the themes folder in the Roomia config folder.",
        advanced: false,
    },
    Field {
        key: "startup.room",
        label: "Room at start",
        kind: Kind::Text,
        applies: Applies::Restart,
        help: "Choose what the app selects when it opens: none opens without a room, last restores the room selected when it last closed, or enter an absolute room-folder path. The default is none; --room takes precedence.",
        advanced: false,
    },
    Field {
        key: "startup.tab",
        label: "Tab a room opens on",
        kind: Kind::Choice(&["leader", "jobs", "memory"]),
        applies: Applies::Live,
        help: "Choose which tab opens with a room: leader for its leader controls, jobs for its job list, or memory for its saved memory. The default is leader; choose another value if you usually start on a different tab.",
        advanced: false,
    },
    Field {
        key: "roomia_binary",
        label: "roomia binary",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "Choose which roomia program the app runs to start leaders, refresh quota, and cancel jobs. Leave it empty (the default) to search beside the app and then in PATH; --roomia takes precedence.",
        advanced: true,
    },
    Field {
        key: "sidebar.show_temporary",
        label: "List temporary rooms",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "Turn this on to include rooms marked for temporary use, such as a room created with roomia init --temporary, in the sidebar; turn it off to hide them. It is off by default.",
        advanced: false,
    },
    Field {
        key: "sidebar.show_missing",
        label: "List rooms whose folder is gone",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "Turn this on to keep rooms in the sidebar after their folder is gone; turn it off to hide those entries. It is off by default, and the sidebar's Show/Hide link can still change this for the current session.",
        advanced: false,
    },
    Field {
        key: "poll.registry_ms",
        label: "Rooms registry read every",
        kind: number(500, 600_000, "ms"),
        applies: Applies::Live,
        help: "Sets how often the app checks the room list and updates the sidebar. Shorter intervals show newly added or changed rooms sooner but trigger more frequent checks; the default is 3000 ms.",
        advanced: true,
    },
    Field {
        key: "poll.room_ms",
        label: "Selected room read every",
        kind: number(200, 600_000, "ms"),
        applies: Applies::Live,
        help: "Sets how often the app refreshes the selected room's details and leader status. Shorter intervals show changes sooner but make the app reread the room more often; the default is 1000 ms.",
        advanced: true,
    },
    Field {
        key: "poll.wake_ms",
        label: "Wake watcher checked every",
        kind: number(200, 600_000, "ms"),
        applies: Applies::Live,
        help: "Sets how often the app checks live leader panes for wake registrations and unread leader mail. Shorter intervals notice unread mail sooner; the default is 1000 ms.",
        advanced: true,
    },
    Field {
        key: "switch.timeout_s",
        label: "Leader handoff timeout",
        kind: number(1, u64::MAX, "s"),
        applies: Applies::Live,
        help: "Sets how long the app waits for the current leader to pass control to the new one before showing that the change has not completed. Increase it if this usually takes longer; the default is 600 seconds.",
        advanced: true,
    },
    Field {
        key: "poll.files_ms",
        label: "Settings and theme files checked every",
        kind: number(200, 600_000, "ms"),
        applies: Applies::Live,
        help: "Sets how often the app checks the settings and theme files for edits made outside the app; the Room page also uses this interval to notice file changes. Shorter intervals show edits sooner but check more often; the default is 2000 ms.",
        advanced: true,
    },
    Field {
        key: "poll.jobs_ms",
        label: "Jobs tab read every",
        kind: number(500, 600_000, "ms"),
        applies: Applies::Live,
        help: "Sets how often the app refreshes the selected room's job list while the Jobs tab is open. Shorter intervals show job updates sooner but read the list more often; the default is 2000 ms.",
        advanced: true,
    },
    Field {
        key: "poll.memory_ms",
        label: "Memory tab read every",
        kind: number(500, 600_000, "ms"),
        applies: Applies::Live,
        help: "Sets how often the app refreshes the selected room's memory while the Memory tab is open. Shorter intervals show changes sooner but read the memory more often; the default is 5000 ms.",
        advanced: true,
    },
    Field {
        key: "poll.activity_ms",
        label: "Leader activity sample",
        kind: number(100, 10_000, "ms"),
        applies: Applies::Live,
        help: "When resuming a room with another running leader, this sets how long the app samples it to judge activity before asking. A longer sample is steadier but waits longer; the default is 800 ms.",
        advanced: true,
    },
    Field {
        key: "quota.refresh_timeout_s",
        label: "Quota refresh timeout",
        kind: number(5, 600, "s"),
        applies: Applies::Live,
        help: "Limits how long Refresh waits for a quota update before showing it as failed. Increase it for slow connections or leave it at the default of 60 seconds.",
        advanced: true,
    },
    Field {
        key: "quota.error_visible_s",
        label: "Quota refresh error shown for",
        kind: number(1, 120, "s"),
        applies: Applies::Live,
        help: "Controls how long a failed quota refresh stays visible. Increase it if the message disappears too quickly; the default is 6 seconds.",
        advanced: true,
    },
    Field {
        key: "jobs.cancel_error_visible_s",
        label: "Cancel error shown for",
        kind: number(1, 120, "s"),
        applies: Applies::Live,
        help: "Controls how long a failed job cancellation stays visible. Increase it if the message disappears too quickly; the default is 8 seconds.",
        advanced: true,
    },
    Field {
        key: "jobs.cancel_timeout_s",
        label: "Job cancel timeout",
        kind: number(5, 600, "s"),
        applies: Applies::Live,
        help: "Limits how long Cancel waits for a job cancellation before reporting a timeout. Increase it for slow systems or leave it at the default of 30 seconds.",
        advanced: true,
    },
    Field {
        key: "jobs.reply_preview_kib",
        label: "Reply preview size",
        kind: number(16, 16_384, "KiB"),
        applies: Applies::Live,
        help: "Sets the maximum amount of a finished job's reply shown in the Jobs panel. A larger value shows more text but can take more memory; the default is 256 KiB.",
        advanced: true,
    },
    Field {
        key: "jobs.progress_bytes",
        label: "Progress excerpt size",
        kind: number(256, 65_536, "bytes"),
        applies: Applies::Live,
        help: "Sets how much of the end of a running job's log is read for its progress line. Larger values show more context but read more data; the default is 2048 bytes.",
        advanced: true,
    },
    Field {
        key: "jobs.review_overdue_minutes",
        label: "Review overdue after",
        kind: number(1, 10_080, "min"),
        applies: Applies::Live,
        help: "Sets how long a finished job can go without a review before the Jobs tab counts it as overdue and can send it to the leader. The default is 60 minutes.",
        advanced: true,
    },
    Field {
        key: "close.confirm_running",
        label: "Ask before closing with running jobs",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "When on, closing with running jobs asks what to do instead of closing immediately. Turn it off only if you prefer to leave jobs running without a prompt; the default is true.",
        advanced: false,
    },
    Field {
        key: "close.cancel_wait_s",
        label: "Close waits for cancels",
        kind: number(1, 120, "s"),
        applies: Applies::Live,
        help: "When closing jobs from the close dialog, this is how long the app waits for cancellation before closing the window anyway. Increase it for slow cancellations; the default is 35 seconds (30 s per-job cancellation plus a final check).",
        advanced: true,
    },
    Field {
        key: "leader.view",
        label: "Leader pane view",
        kind: Kind::Choice(LEADER_VIEWS),
        applies: Applies::Live,
        help: "Choose how a leader pane shows its session: terminal (the default) is the CLI itself; chat is a read-only chat mirror of the conversation, for Claude Code leaders whose status line runs roomia statusline. Typing still goes to the terminal, and the button in the pane header switches on the spot. A room can override it with view under [leader] in its room.toml.",
        advanced: false,
    },
    Field {
        key: "leader.end_grace_ms",
        label: "Leader end grace",
        kind: number(0, 10_000, "ms"),
        applies: Applies::Live,
        help: "When closing the window, this sets how long running leaders get to stop before the app ends them. Increase it for slow shutdowns or leave it at the default of 1500 ms.",
        advanced: true,
    },
    Field {
        key: "leader.idle_mail_s",
        label: "Idle leader notice after",
        kind: number(0, 3600, "s"),
        applies: Applies::Live,
        help: "When a leader's terminal stays quiet this long while its mail is unread, its pane shows a notice. 0 turns the notice off; the default is 60 seconds.",
        advanced: true,
    },
    Field {
        key: "terminal.quit_grace_ms",
        label: "Leader grace on quit",
        kind: number(0, 10_000, "ms"),
        applies: Applies::Live,
        help: "When quitting outside the normal window-close flow, this sets how long running leaders get to stop before the app ends them. Increase it for slower shutdowns or use the default of 500 ms.",
        advanced: true,
    },
    Field {
        key: "render.gpu",
        label: "Graphics card",
        kind: Kind::Choice(&["auto", "integrated", "discrete"]),
        applies: Applies::Restart,
        help: "Use auto to let the renderer choose, integrated to prefer the lower-power card (which can avoid waking a suspended card), or discrete for the dedicated card. The default is auto.",
        advanced: false,
    },
    Field {
        key: "editor.command",
        label: "Editor command",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "The command that opens a changed file from the Jobs tab and the merge queue, for example code -g {file}:{line}. It is split into arguments without a shell, so ; and & are plain characters; use quotes around an argument with spaces. {file} is the full path, and {line} and {col} are replaced with the position (1 when unknown); a command without {line} gets nothing appended. Leave it empty (the default) to use the system's default app for the file.",
        advanced: false,
    },
    Field {
        key: "project_editor",
        label: "Project tab editor",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "The command that \"Open in editor\" in the Project tab runs, for example zed {file}:{line}, split into arguments without a shell like editor.command; leave it empty (the default) to use $VISUAL, $EDITOR, then zed, code or subl found on PATH.",
        advanced: false,
    },
    Field {
        key: "profile.default",
        label: "Default profile",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "Choose the profile used by roomia init when no profile name is given. The default is standard; change it if new rooms should normally start with another profile.",
        advanced: false,
    },
    Field {
        key: "posture.mode",
        label: "Posture mode",
        kind: Kind::Choice(&["auto", "conserve", "balanced", "spend"]),
        applies: Applies::Live,
        help: "Use auto to calculate the stance from quota readings, or force conserve, balanced, or spend to keep the briefing on that stance. The default is auto.",
        advanced: false,
    },
    Field {
        key: "posture.leader",
        label: "Default leader account",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "Set an account name when automatic detection chooses the wrong leader. Leave it empty for automatic detection; the default is empty.",
        advanced: false,
    },
    Field {
        key: "posture.stale_minutes",
        label: "Stale quota reading",
        kind: number(0, 43_200, "min"),
        applies: Applies::Live,
        help: "A leader quota reading older than this is stale, which changes the posture briefing to unknown until a fresh reading arrives. The default is 30; lower it for stricter freshness or raise it to keep older readings longer.",
        advanced: true,
    },
    Field {
        key: "posture.remind_minutes",
        label: "Posture reminder interval",
        kind: number(0, 43_200, "min"),
        applies: Applies::Live,
        help: "Repeat the posture reminder after this many minutes. The default is 0, which repeats only when the stance changes; set a number of minutes to repeat it as well.",
        advanced: true,
    },
    Field {
        key: "posture.conserve",
        label: "Conserve advice",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "Replace the built-in advice shown when the stance is conserve. Leave it empty to use the default text.",
        advanced: true,
    },
    Field {
        key: "posture.balanced",
        label: "Balanced advice",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "Replace the built-in advice shown when the stance is balanced. Leave it empty to use the default text.",
        advanced: true,
    },
    Field {
        key: "posture.spend",
        label: "Spend advice",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "Replace the built-in advice shown when the stance is spend. Leave it empty to use the default text.",
        advanced: true,
    },
    Field {
        key: "posture.unknown",
        label: "Unknown-posture advice",
        kind: Kind::Text,
        applies: Applies::Live,
        help: "Replace the built-in advice shown when quota is unknown. Leave it empty to use the default, which keeps work conservative until a reading arrives.",
        advanced: true,
    },
    Field {
        key: "statusline.keep_prompts",
        label: "Status line finished prompts",
        kind: number(0, 1_000, "prompts"),
        applies: Applies::Live,
        help: "Controls how many later user prompts keep a successful finished job visible in auto dismiss mode; the default is 5. Set 0 to remove it after the next prompt.",
        advanced: true,
    },
    Field {
        key: "statusline.dismiss",
        label: "Status line dismiss mode",
        kind: Kind::Choice(&["auto", "leader"]),
        applies: Applies::Live,
        help: "auto removes finished jobs by prompt and time rules, while leader lets the leader remove them with a command; the default is auto.",
        advanced: false,
    },
    Field {
        key: "statusline.quota",
        label: "Status line quota",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "Shows the leader's usage limits and warnings in the status line; the default is true. Turn it off with false to keep the line shorter.",
        advanced: false,
    },
    Field {
        key: "statusline.role",
        label: "Status line role",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "Adds each job's assigned role in parentheses to the status line; the default is true. Turn it off with false when the extra text is distracting.",
        advanced: false,
    },
    Field {
        key: "statusline.chair",
        label: "Status line chair",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "Shows each job's position number beside its agent icon, such as #3; the default is true. Turn it off with false for a shorter line.",
        advanced: false,
    },
    Field {
        key: "statusline.time",
        label: "Status line elapsed time",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "Shows how long each job has run, or how long ago a failed job finished; the default is true. Turn it off with false to hide timing.",
        advanced: false,
    },
    Field {
        key: "statusline.account",
        label: "Status line account number",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "Adds an account number to the agent icon when several accounts use the same service, such as cl3; the default is true. Turn it off with false to hide the number.",
        advanced: false,
    },
    Field {
        key: "statusline.model",
        label: "Status line model",
        kind: Kind::Choice(&["auto", "always", "never"]),
        applies: Applies::Live,
        help: "Controls model names after job times: auto shows them only when they differ from the agent's default, always shows them, and never hides them; the default is auto.",
        advanced: false,
    },
    Field {
        key: "statusline.icons",
        label: "Status line icons",
        kind: Kind::Choice(&["nerd", "text"]),
        applies: Applies::Live,
        help: "Chooses text labels such as cl for Claude or nerd symbols that need a compatible font; the default is text. Use text if the symbols show incorrectly.",
        advanced: false,
    },
    Field {
        key: "on_finish.report",
        label: "Report unread finishes",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "At the next interaction, asks the leader to report unread finished jobs together; the default is true. Turn it off with false to reduce follow-up prompts.",
        advanced: false,
    },
    Field {
        key: "on_finish.channel",
        label: "Claude Code job notices",
        kind: Kind::Bool,
        applies: Applies::Live,
        help: "Tells a Claude Code leader when a background job finishes, so it does not poll; the default is true. Turn it off with false.",
        advanced: false,
    },
    Field {
        key: "on_finish.verbosity",
        label: "Job notice verbosity",
        kind: Kind::Choice(&["short", "normal", "full"]),
        applies: Applies::Live,
        help: "Sets how much detail background-job notices carry: short (job id and state on one line), normal (the default), or full (normal plus diff stat and check counts).",
        advanced: false,
    },
    Field {
        key: "garden.max_parallel",
        label: "Garden batches at once",
        kind: number(1, 8, ""),
        applies: Applies::Live,
        help: "Sets how many roomia vault garden --apply batches may call their gardeners at the same time; the room's free chairs still apply. The default is 1, which runs batches one after another.",
        advanced: true,
    },
];

/// Floating-point keys in `Settings` outside [`FIELDS`].
pub(super) struct FloatField {
    pub(super) key: &'static str,
    pub(super) min: f64,
    pub(super) max: Option<f64>,
}

pub(super) const FLOAT_FIELDS: &[FloatField] = &[
    FloatField {
        key: "posture.tight_used",
        min: 0.0,
        max: Some(100.0),
    },
    FloatField {
        key: "posture.ahead_of_pace",
        min: 0.0,
        max: Some(100.0),
    },
    FloatField {
        key: "posture.spare_left",
        min: 0.0,
        max: Some(100.0),
    },
    FloatField {
        key: "posture.spare_within",
        min: 0.0,
        max: Some(1.0),
    },
    FloatField {
        key: "posture.avoid_used",
        min: 0.0,
        max: Some(100.0),
    },
    FloatField {
        key: "statusline.keep_minutes",
        min: 0.0,
        max: None,
    },
    FloatField {
        key: "statusline.leader_grace",
        min: 0.0,
        max: None,
    },
    FloatField {
        key: "on_finish.leave_after",
        min: 0.0,
        max: None,
    },
];

pub(super) fn float_field(key: &str) -> Option<&'static FloatField> {
    FLOAT_FIELDS.iter().find(|field| field.key == key)
}

/// Keys that older files may still hold. They are read without an error and are not reported as
/// unknown, but they have no default, no help and no row in the settings listing.
/// `quota.near_cap_points` is ignored since the quota bar colours use fixed 50, 80 and 95%
/// thresholds.
pub const RETIRED_KEYS: &[&str] = &[
    "quota.near_cap_points",
    "approvals.call_default",
    "approvals.quota_ask",
    "approvals.role",
    "approvals.conversation",
];

pub(super) fn is_known_key(key: &str) -> bool {
    RETIRED_KEYS.contains(&key)
        || field(key).is_some()
        || float_field(key).is_some()
        || key == "statusline.default_models"
        || key == HIDDEN_ROOMS_KEY
        || key == "approvals.accounts"
}

pub(super) fn is_known_section(section: &str) -> bool {
    let prefix = format!("{section}.");
    FIELDS.iter().any(|field| field.key.starts_with(&prefix))
        || FLOAT_FIELDS
            .iter()
            .any(|field| field.key.starts_with(&prefix))
        || section == "statusline"
        // `approvals.accounts` is a table without a row in FIELDS.
        || section == "approvals"
}

/// The field for a dotted key.
pub fn field(key: &str) -> Option<&'static Field> {
    FIELDS.iter().find(|field| field.key == key)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::super::test_support::*;
    use super::*;

    #[test]
    fn idle_mail_delay_defaults_to_a_minute_and_zero_is_allowed() {
        assert_eq!(Settings::default().leader.idle_mail_s, 60);
        let (_dir, path) = file("{}");
        let mut loaded = SettingsFile::load(&path).unwrap();
        loaded.set("leader.idle_mail_s", json!(0)).unwrap();
        assert_eq!(loaded.settings().leader.idle_mail_s, 0);
        assert!(loaded.set("leader.idle_mail_s", json!(3601)).is_err());
    }

    #[test]
    fn every_field_has_a_default_that_passes_its_own_check() {
        for field in FIELDS {
            let value = Settings::default_value(field.key)
                .unwrap_or_else(|| panic!("{} has no default", field.key));
            check_value(field, &value).unwrap();
            assert_eq!(Settings::default().value(field.key), Some(value));
        }
        // Every key of the struct is known to check() and none shows up as unknown.
        let defaults = serde_json::to_value(Settings::default()).unwrap();
        let root = defaults.as_object().unwrap();
        let (parsed, unknown) = check(root).unwrap();
        assert_eq!(parsed, Settings::default());
        assert!(unknown.is_empty(), "{unknown:?}");
        for (key, value) in root {
            if ["chairs", "above_default", "model_permissions"].contains(&key.as_str()) {
                continue;
            }
            match value {
                Value::Object(table) => {
                    for sub in table.keys() {
                        assert!(is_known_key(&format!("{key}.{sub}")), "{key}.{sub}");
                    }
                }
                _ => assert!(field(key).is_some(), "{key}"),
            }
        }
    }

    #[test]
    fn the_graphics_card_defaults_to_auto_and_takes_only_its_choices() {
        assert_eq!(Settings::default().render.gpu, "auto");
        let (_dir, path) = file("{\"render\": {\"gpu\": \"discrete\"}}");
        let mut file = SettingsFile::load(&path).unwrap();
        assert_eq!(file.settings().render.gpu, "discrete");
        file.set("render.gpu", json!("auto")).unwrap();
        assert_eq!(file.settings().render.gpu, "auto");
        assert!(file.set("render.gpu", json!("fastest")).is_err());
        assert_eq!(field("render.gpu").unwrap().applies, Applies::Restart);
        // A word outside the list, written by an older version, still loads.
        let old_dir = tempfile::tempdir().unwrap();
        let old = old_dir.path().join(FILE_NAME);
        fs::write(&old, r#"{"render": {"gpu": "fastest"}}"#).unwrap();
        assert_eq!(
            SettingsFile::load(&old).unwrap().settings().render.gpu,
            "fastest"
        );
    }

    #[test]
    fn poll_wake_ms_defaults_to_1000_validates_range_and_round_trips() {
        assert_eq!(Settings::default().poll.wake_ms, 1000);
        let wake = field("poll.wake_ms").unwrap();
        assert!(wake.advanced);
        assert_eq!(wake.applies, Applies::Live);

        let (_dir, path) = file("{}");
        let mut loaded = SettingsFile::load(&path).unwrap();
        assert_eq!(loaded.settings().poll.wake_ms, 1000);

        loaded.set("poll.wake_ms", json!(500)).unwrap();
        assert_eq!(loaded.settings().poll.wake_ms, 500);
        assert_eq!(
            SettingsFile::load(&path).unwrap().settings().poll.wake_ms,
            500
        );

        assert!(loaded.set("poll.wake_ms", json!(199)).is_err());
        assert!(loaded.set("poll.wake_ms", json!(600_001)).is_err());
        assert!(loaded.set("poll.wake_ms", json!("fast")).is_err());

        loaded.unset("poll.wake_ms").unwrap();
        assert_eq!(loaded.explicit("poll.wake_ms"), None);
        assert_eq!(loaded.settings().poll.wake_ms, 1000);
    }
}
