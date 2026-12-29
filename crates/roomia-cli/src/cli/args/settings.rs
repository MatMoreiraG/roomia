use std::path::PathBuf;

use clap::Subcommand;

#[derive(Subcommand)]
pub(crate) enum SettingsAction {
    /// List Settings window keys with their defaults and descriptions.
    ///
    /// Use --all to include advanced keys. Routing keys are relative to each agent's table.
    List {
        /// Include the advanced settings.
        #[arg(long)]
        all: bool,
    },
    /// Print the value in use for a settings.json key.
    ///
    /// Also takes model_permissions.accounts.ACCOUNT.models.MODEL and .efforts.EFFORT.
    Get { key: String },
    /// Set a settings.json key, with the checks of the app's Settings window. Only the user, from
    /// their own terminal.
    Set {
        key: String,
        /// true or false, a number, a word, or a comma-separated list, as the key takes.
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
    /// Remove a settings.json key so its default applies. Only the user, from their own terminal.
    Unset { key: String },
}

#[derive(Subcommand)]
pub(crate) enum ThemeAction {
    /// List the default theme and the files in the themes folder; * marks the one in use.
    List,
    /// Print the theme in use: its name, file and contents.
    Show,
    /// Use a theme from `roomia theme list` (`default` is theme.toml). Only the user, from their
    /// own terminal.
    Set { name: String },
}

#[derive(Subcommand)]
pub(crate) enum HardwareAction {
    /// Print each hardware.toml setting as the file has it, or its default.
    Show,
    /// Set a hardware.toml key, with the checks of the app's Settings window. Only the user, from
    /// their own terminal.
    Set {
        /// A key `roomia hardware show` prints.
        key: String,
        /// true or false, a number or a word, as the key takes.
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum ProfileAction {
    /// List roomia's standard profile and the user's profiles; * marks the default.
    List,
    /// Print a profile (the default without NAME) and check it.
    Show { name: Option<String> },
    /// Check profile NAME read only: "file valid" (it parses and passes the schema) and "ready
    /// here" (its accounts exist, its agents are installed and logged in on this machine).
    /// Exits 0 only when both hold.
    Check { name: String },
    /// Show how this room differs from its profile: "profile X" or "profile X (custom)".
    Diff,
    /// Put the profile's values back in this room's room.toml and routing.toml.
    Reset,
    /// Put this room on profile NAME and keep its values; what differs shows as custom. Only
    /// from your own terminal.
    Keep { name: String },
    /// Put this room on profile NAME with every one of its values. Only from your own terminal.
    Apply { name: String },
    /// Save this room's settings as the new profile NAME and put the room on it. Only from your
    /// own terminal.
    SaveAs { name: String },
    /// Leader: change a setting the room's profile marks in leader_may_change. Logged.
    Set {
        /// The setting, such as room.chairs or routing.claude.weight.
        setting: String,
        /// The new value as TOML (3, true, "10m"); a bare word is a string.
        value: String,
        /// Why; kept in the change log.
        #[arg(long)]
        reason: String,
        /// Who makes the change, for the log.
        #[arg(long, default_value = "leader (roomia profile set)")]
        by: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum LessonAction {
    /// Add a lesson, using the latest completed job unless given an ID.
    Add {
        /// Agent the lesson is about.
        agent: String,
        /// Lesson text.
        text: String,
        /// Job to attach the lesson to; the latest completed job when omitted.
        #[arg(long)]
        job: Option<String>,
    },
    /// Read the log next to the current card and archive it if over the limit.
    Review {
        /// Agent whose lesson log to review.
        agent: String,
    },
    /// Write a lesson into the agent's room notes.
    Promote {
        /// Agent whose notes get the lesson.
        agent: String,
        /// Lesson text.
        text: String,
        /// Write to the user's notes shared by all rooms.
        #[arg(long)]
        user: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum TestsAction {
    /// Print the detected [tests] block.
    Detect {
        /// Add detected commands to room.toml, keeping existing commands.
        #[arg(long)]
        write: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum LanguagesAction {
    /// List every language file, where it came from, its test command and whether that command
    /// may run, then the skipped files with the reason (the default).
    List,
    /// Approve the test_command of language ID from a user or room language file, once for
    /// this room. Asks at a terminal; agents cannot approve.
    Approve {
        /// Language id: the file name without .toml.
        id: String,
    },
    /// Show what roomia reads from each FILE with the current language files: lang, doc,
    /// outline items and imports.
    Scan {
        /// Files to read.
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
}

#[derive(Subcommand)]
pub(crate) enum UpdateAction {
    /// Ask GitHub for the newest release and compare it with this build. Runs only when asked
    /// and sends what the app's check sends.
    Check,
}

#[derive(Subcommand)]
pub(crate) enum CrashAction {
    /// List the crash reports, newest first.
    List,
    /// Print one report; the newest without NAME.
    Show {
        /// A file name `roomia crash list` shows.
        name: Option<String>,
    },
}
