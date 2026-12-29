use std::path::PathBuf;

use clap::Subcommand;

use super::parse_agent_name;

// What `roomia rooms delete` removes. Not a doc comment, as on `BriefArgs`.
#[derive(clap::Args)]
pub(crate) struct DeleteArgs {
    /// Only remove the room from the list, at once; its folder and all its data stay.
    #[arg(long, conflicts_with_all = ["list_entry", "settings", "sessions", "jobs", "vault"])]
    pub(crate) forget_only: bool,
    /// Remove the room's entry in the rooms list.
    #[arg(long)]
    pub(crate) list_entry: bool,
    /// Reset room settings: room.toml (all but where the project is), routing.toml, the
    /// profile difference and log, the trust record and the usage history.
    #[arg(long)]
    pub(crate) settings: bool,
    /// Delete the saved leader sessions and leader history.
    #[arg(long)]
    pub(crate) sessions: bool,
    /// Delete job records, logs and kept job checkouts.
    #[arg(long)]
    pub(crate) jobs: bool,
    /// Delete vault notes, memory graph, minutes and deliverables.
    #[arg(long)]
    pub(crate) vault: bool,
    /// Remove the chosen parts. Without it they are only printed.
    #[arg(long)]
    pub(crate) yes: bool,
}

#[derive(Subcommand)]
pub(crate) enum RoomsAction {
    /// Rename this room's project folder in place. Jobs, retained checkouts, the merge queue,
    /// trust and saved leader sessions follow it. A running leader or job defers the rename.
    #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
    Rename {
        /// New folder name, in the same parent folder.
        name: String,
    },
    /// Resume an interrupted rename by its journal operation ID.
    #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
    #[command(hide = true)]
    RecoverRename { operation: String },
    /// Check this room at its current folder against its registered identity and move saved
    /// leader sessions left under an earlier name.
    Relink {
        /// The room's project folder, when discovery cannot find it next to the room.
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Add an existing room to the rooms list without `init`: the room in DIR, DIR/room or
    /// DIR/.roomia. Creates no room.
    Add {
        /// The room folder, or the project folder that holds it.
        dir: PathBuf,
    },
    /// Remove the room in DIR from the rooms list, or delete its data. Each part has its own
    /// flag, as each has a checkbox in the app's Delete dialog. Without --yes it prints what
    /// would be removed and changes nothing; --forget-only needs no --yes. Refused while a leader
    /// of the room runs or a job of it runs, waits or is queued. The project's files stay.
    Delete {
        /// The room folder, or the project folder that holds it.
        dir: PathBuf,
        #[command(flatten)]
        parts: DeleteArgs,
    },
    /// Hide the room in DIR from the app's sidebar, as its Hide does (`sidebar.hidden_rooms`).
    /// The room and its data stay. Only from your own terminal.
    Hide {
        /// The room folder, or the project folder that holds it.
        dir: PathBuf,
    },
    /// Show a hidden room in the app's sidebar again. Only from your own terminal.
    Show {
        /// The room folder, the project folder that holds it, or its entry in
        /// `sidebar.hidden_rooms`.
        dir: PathBuf,
    },
    /// Preview which registry entries have missing folders.
    Prune {
        /// Remove the matching entries from the registry.
        #[arg(long)]
        confirm: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum RoomSettingAction {
    /// Print one setting, such as room.chairs, vault.wiki or routing.claude.weight; without KEY,
    /// every setting with its value.
    Get { key: Option<String> },
    /// Change one setting. Only from your own terminal. Logged.
    Set {
        key: String,
        /// The new value as TOML (3, true, "10m"); a bare word is a string.
        #[arg(allow_hyphen_values = true)]
        value: String,
    },
    /// Remove one room or routing setting, so its default applies. Only from your own terminal.
    /// Logged.
    Unset {
        /// Setting to remove, such as room.chairs or routing.claude.weight.
        key: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum HandoffAction {
    /// Print a task block to paste into Gemini.
    Gemini {
        /// Task text to put in the handoff.
        task: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum LeaderAction {
    /// End the room's running leader. Only the user, from their own terminal.
    Stop {
        /// Process to end, when several leaders of the room run.
        #[arg(long)]
        pid: Option<u32>,
    },
    /// Ask the room's running leader to hand off to ACCOUNT, as the app's switcher does, and
    /// print the steps left. Only the user, from their own terminal.
    Switch {
        /// Account to switch the leader to.
        #[arg(value_parser = parse_agent_name)]
        account: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum LeaderSwitchAction {
    /// Ask to switch the room's leader to an account.
    Request {
        /// Account to switch the leader to.
        account: String,
    },
    /// Print the pending switch request as JSON.
    Status,
    /// Cancel the pending switch request.
    Cancel,
}
