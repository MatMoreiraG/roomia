use std::path::PathBuf;

use clap::{Subcommand, ValueEnum};

use super::parse_agent_name;

#[derive(Subcommand)]
pub(crate) enum ApprovalsAction {
    /// Answer a pending request, or every one with --all, from your own terminal outside agent
    /// sessions.
    Answer {
        /// Request id, as `roomia approvals list` prints it.
        #[arg(required_unless_present = "all")]
        id: Option<String>,
        #[arg(value_enum, required_unless_present = "all")]
        decision: Option<ApprovalAnswer>,
        /// Show every waiting request and approve or deny them all; approving asks once.
        #[arg(long, value_enum, value_name = "approve|deny", conflicts_with_all = ["id", "decision"])]
        all: Option<ApprovalAnswer>,
    },
    /// Always allow or deny one kind for an account, or restore prompts with ask.
    Policy {
        /// Account id, as shown by roomia approvals list.
        account: String,
        #[arg(value_parser = ["quota-ask", "role", "caps", "effort", "call-default", "conversation-limit"])]
        kind: String,
        #[arg(value_enum)]
        decision: ApprovalPolicy,
    },
    /// List the waiting requests, reasons and time left.
    List,
    /// Show a request, ask for confirmation and approve it. Only works in your own terminal,
    /// outside agent sessions.
    Approve {
        /// Request id, as `roomia approvals list` prints it.
        id: String,
    },
    /// Deny a request, which cancels its call. Only works in your own terminal, outside agent
    /// sessions.
    Deny {
        /// Request id, as `roomia approvals list` prints it.
        id: String,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum ApprovalAnswer {
    Approve,
    Deny,
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum ApprovalPolicy {
    Allow,
    Deny,
    Ask,
}

#[derive(Subcommand)]
pub(crate) enum LimitsAction {
    /// Set the 5 h and weekly caps for an account.
    Set {
        /// Account to set limits for.
        #[arg(value_parser = parse_agent_name)]
        account: String,
        /// 5 h usage cap in percent.
        #[arg(long, value_name = "CAP")]
        five_hour: u8,
        /// Weekly usage cap in percent.
        #[arg(long, value_name = "CAP")]
        weekly: u8,
        /// From this 5 h usage a leader's call needs approval. Kept when
        /// omitted. Set a level below the cap in the general budgets.toml.
        #[arg(long, value_name = "ASK", conflicts_with = "room")]
        five_hour_ask: Option<u8>,
        /// The weekly ask level, as --five-hour-ask.
        #[arg(long, value_name = "ASK", conflicts_with = "room")]
        weekly_ask: Option<u8>,
        /// Write the caps as a room override instead of the general budgets file.
        #[arg(long)]
        room: bool,
        /// With --room: when the override expires, as RFC 3339 or local YYYY-MM-DDTHH:MM.
        #[arg(long, requires = "room", value_name = "DATETIME")]
        until: Option<String>,
    },
    /// Remove an account's general budget, or with --room the room's override. Only from your
    /// own terminal.
    Clear {
        /// Account whose limits to remove.
        #[arg(value_parser = parse_agent_name)]
        account: String,
        /// Remove the room override instead of the caps and ask levels in the general
        /// budgets.toml.
        #[arg(long)]
        room: bool,
    },
}

#[derive(Subcommand)]
pub(crate) enum AccountAction {
    /// Create an isolated config directory for a new account and log in.
    Add {
        /// Service to add an account for, such as claude or codex.
        service: String,
        /// Account name; derived from the service when omitted.
        #[arg(long)]
        name: Option<String>,
        /// Label shown for the account.
        #[arg(long)]
        label: Option<String>,
        /// Confirm that the account is yours (needed when not in a terminal).
        #[arg(long)]
        yes: bool,
        /// How to sign in: only `login`, the CLI's own login with your subscription. roomia takes
        /// no token or API key; for Anthropic's API, use OpenCode.
        #[arg(long)]
        method: Option<String>,
        /// Create the account without running the login.
        #[arg(long)]
        no_login: bool,
    },
    /// List extra accounts.
    List {
        /// Print the accounts as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run the login again for an account.
    Login {
        /// Account to log in.
        name: String,
    },
    /// Remove an account and its config directory.
    Remove {
        /// Account to remove.
        name: String,
    },
    /// Use an existing config directory as an account.
    Link {
        /// Account name to link.
        name: String,
        /// Service the directory belongs to.
        #[arg(requires = "dir")]
        service: Option<String>,
        /// Config directory to use.
        #[arg(requires = "service")]
        dir: Option<PathBuf>,
        /// Confirm that the account is yours.
        #[arg(long)]
        yes: bool,
    },
    /// Recognise DIR as another config directory of account NAME (for example the one an
    /// interactive session runs in), so a leader there is known as NAME. `~/.claude-NAME` and
    /// `~/.codex-NAME` are recognised without this.
    Alias {
        /// Account the directory belongs to.
        name: String,
        /// Config directory to recognise.
        dir: PathBuf,
        /// Forget the alias instead.
        #[arg(long)]
        remove: bool,
    },
    /// Set your preference among extra accounts: the primary (claude, codex) always comes first,
    /// then NAMES in order, then the rest by name. Among equals, routing picks the earlier.
    Order {
        /// Account names in the order to prefer.
        #[arg(required = true)]
        names: Vec<String>,
    },
    /// Show account NAME (its id or current name, the primary included: claude, codex) as NEW in
    /// every room. Jobs and costs keep the id, so history stays with the account. NEW equal to
    /// the id goes back to the id. `label` is the same command: it sets the display name of the
    /// app's Settings, not the per-room label that `account add --label` writes.
    #[command(visible_alias = "label")]
    Rename {
        /// Account name or id to rename.
        name: String,
        /// New name; the id restores it.
        new: String,
    },
}
