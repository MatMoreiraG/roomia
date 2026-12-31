use std::{path::PathBuf, time::Duration};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use roomia_core::call_policy::{Continue, parse_duration};

use crate::{cost, jobs_history, plugin, project_cmd, providers, sandbox_cmd, scores_cmd};

mod accounts;
mod jobs;
mod rooms;
mod settings;
mod vault;

pub(crate) use accounts::*;
pub(crate) use jobs::*;
pub(crate) use rooms::*;
pub(crate) use settings::*;
pub(crate) use vault::*;

#[derive(Parser)]
#[command(
    name = "roomia",
    about = "Run AI agents in a shared room",
    version = env!("ROOMIA_CLI_VERSION")
)]
pub(crate) struct Cli {
    /// Room folder to use instead of the nearest one.
    #[arg(long, global = true)]
    pub(crate) room: Option<PathBuf>,
    #[command(subcommand)]
    pub(crate) command: Action,
}

// The optional fields of `roomia call`; each one is added to the prompt under its own label.
// Not a doc comment: clap could take it as the help of the command that flattens this.
#[derive(clap::Args)]
pub(crate) struct BriefArgs {
    /// What the job must achieve. Can stand in for the task.
    #[arg(long, value_name = "TEXT")]
    goal: Option<String>,
    /// Something already decided, a rejected alternative included. Repeatable.
    #[arg(long, value_name = "TEXT")]
    decided: Vec<String>,
    /// Restrictions on this job.
    #[arg(long, value_name = "TEXT")]
    limits: Option<String>,
    /// The files or places that matter and why.
    #[arg(long = "where", value_name = "TEXT")]
    location: Option<String>,
    /// What must be true when the job is finished.
    #[arg(long, value_name = "TEXT")]
    done: Option<String>,
}

impl From<BriefArgs> for roomia_core::jobs::Brief {
    fn from(args: BriefArgs) -> Self {
        Self {
            goal: args.goal,
            decided: args.decided,
            limits: args.limits,
            location: args.location,
            done: args.done,
        }
    }
}

#[derive(Subcommand)]
// The Call variant carries every call option and is much larger than the rest; issue 223 splits the dispatch.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Action {
    /// Read the room without saving state or starting agent commands.
    Status {
        /// Print the room and room index as JSON.
        #[arg(long)]
        json: bool,
        /// Include temporary rooms in the JSON index.
        #[arg(long, requires = "json")]
        all: bool,
    },
    /// List the rooms, or manage the rooms registry.
    Rooms {
        /// Print the room index as JSON.
        #[arg(long)]
        json: bool,
        /// Include temporary rooms in the listing.
        #[arg(long)]
        all: bool,
        #[command(subcommand)]
        action: Option<RoomsAction>,
    },
    /// Prepare a task for the user to paste into Gemini.
    Handoff {
        #[command(subcommand)]
        command: HandoffAction,
    },
    /// Request, inspect, or cancel a leader switch.
    #[command(hide = true)]
    LeaderSwitch {
        #[command(subcommand)]
        action: LeaderSwitchAction,
    },
    /// Show room jobs in a status line.
    Statusline {
        /// Read room jobs and leader quota without the Claude Code stdin hook.
        #[arg(long)]
        standalone: bool,
        /// Print the status line without color.
        #[arg(long)]
        no_color: bool,
    },
    /// Create a room here from a profile (the default profile without NAME), or re-initialize
    /// an existing room.
    Init {
        /// Workspace folder the room works on; defaults to the room folder.
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Hide this room from room listings by default.
        #[arg(long)]
        temporary: bool,
        /// Profile for a new room; `roomia profile list` shows them.
        profile: Option<String>,
    },
    /// Read and change this room's settings, as the app's Room and Settings pages do.
    Room {
        #[command(subcommand)]
        action: RoomSettingAction,
    },
    /// List, show, compare and switch room profiles.
    Profile {
        #[command(subcommand)]
        action: ProfileAction,
    },
    /// List the settings the Roomia app's Settings window knows.
    Settings {
        #[command(subcommand)]
        action: SettingsAction,
    },
    /// List, show and choose the Roomia app's theme files.
    Theme {
        #[command(subcommand)]
        action: ThemeAction,
    },
    /// Show and set the Roomia app's hardware.toml.
    Hardware {
        #[command(subcommand)]
        action: HardwareAction,
    },
    /// Answer the install questions (everything pre-selected) to write your default profile.
    Setup {
        /// Name of the new profile (asked otherwise; `mine` when accepting every answer).
        #[arg(long)]
        name: Option<String>,
        /// Accept every pre-selected answer without asking; also when stdin is not a terminal.
        #[arg(long, short, conflicts_with = "ask")]
        yes: bool,
        /// Ask the questions even when stdin is not a terminal (answers piped in, one per line).
        #[arg(long)]
        ask: bool,
        /// Do not make the new profile the default.
        #[arg(long)]
        no_default: bool,
    },
    /// Show agent roles and allowed actions.
    Agents {
        /// Print the manual card for an agent, or all cards when no name is given.
        #[arg(long, num_args = 0..=1, default_missing_value = "")]
        manual: Option<String>,
        /// Print JSON, as when the output is not a terminal.
        #[arg(long)]
        json: bool,
    },
    /// Add, review or promote lessons about an agent in this room.
    Lessons {
        #[command(subcommand)]
        action: LessonAction,
    },
    /// Add a lesson to this room's log.
    Lesson {
        /// Agent the lesson is about.
        agent: String,
        /// Lesson text.
        lesson: String,
    },
    /// Add and manage extra accounts of a service (claude2, codex2, ...).
    Account {
        #[command(subcommand)]
        action: AccountAction,
    },
    /// Log in to the provider for an isolated instance.
    Login {
        /// Agent or account to log in.
        agent: String,
        /// Confirm that the account is yours (needed when not in a terminal).
        #[arg(long)]
        yes: bool,
    },
    /// Trust a workspace (only from your own terminal) or list trusted workspaces.
    Trust {
        /// Workspace to trust; defaults to the room workspace or the current folder.
        #[arg(conflicts_with = "list")]
        path: Option<PathBuf>,
        /// List trusted workspaces instead of adding one.
        #[arg(long)]
        list: bool,
    },
    /// Remove a workspace from the trust list.
    Untrust {
        /// Workspace to remove; defaults to the room workspace or the current folder.
        path: Option<PathBuf>,
    },
    /// Check what would refuse a call before it starts: each agent's program, login and linked
    /// CLI configuration.
    Doctor,
    /// Check or confirm agents whose senior role can run without a required sandbox.
    Sandbox {
        #[command(subcommand)]
        action: sandbox_cmd::Action,
    },
    /// List waiting calls, answer a request or set a standing policy for an account.
    Approvals {
        #[command(subcommand)]
        action: ApprovalsAction,
    },
    /// Show or set quota caps for delegated calls.
    Limits {
        #[command(subcommand)]
        action: Option<LimitsAction>,
    },
    /// Reserve an agent for this room so no other room can call it.
    Pin {
        /// Agent or account to reserve.
        agent: String,
        /// Remove this room's reservation instead of adding one.
        #[arg(long)]
        remove: bool,
    },
    /// Start a delegated agent call and print its reply.
    Call {
        /// Agent or account to call; auto picks one.
        #[arg(value_parser = parse_agent_name)]
        agent: String,
        /// Task text passed to the agent. Required unless --goal is given.
        #[arg(allow_hyphen_values = true, required_unless_present = "goal")]
        task: Option<String>,
        #[command(flatten)]
        brief: BriefArgs,
        /// Model to use. Without it nothing starts and the call prints the models to choose from;
        /// --continue with a job and --from-saved take that job's model.
        /// The menu refreshes stale quota readings (Claude uses a small paid Haiku call).
        #[arg(long)]
        model: Option<String>,
        /// Kind of task the menu of models is for: build, analyze, document or plan.
        #[arg(long, value_name = "KIND", value_parser = parse_category)]
        category: Option<roomia_core::scores::Category>,
        /// Size of the task for the menu: 1 (up to 15 minutes of a skilled person), 2 (an hour)
        /// or 3 (four hours).
        #[arg(long, value_name = "1|2|3", value_parser = parse_level)]
        level: Option<roomia_core::scores::Level>,
        /// Minimum score out of 10 for the category. Unrated models remain eligible.
        #[arg(long, value_parser = clap::value_parser!(u8).range(0..=10))]
        score: Option<u8>,
        /// Page of the menu to print.
        #[arg(long, value_name = "N", conflicts_with = "model")]
        menu_page: Option<usize>,
        /// Optional explanation for the user. An ask mark still needs approval.
        #[arg(long)]
        model_reason: Option<String>,
        /// One or two lines explaining why a role above the agent's highest role is needed.
        /// Opens a 60 s approval card in the Roomia app; refused without it.
        #[arg(long)]
        role_reason: Option<String>,
        /// One or two lines explaining why a timeout longer than the role's default time limit
        /// (15m for intern, 60m for junior and senior) is needed. Opens a 60 s approval card in
        /// the Roomia app; refused without it.
        #[arg(long)]
        caps_reason: Option<String>,
        /// Use a model missing from the provider cache. Room-configured model lists still apply.
        #[arg(long)]
        allow_unknown_model: bool,
        /// Role for the call: intern, junior or senior.
        #[arg(long)]
        role: Option<String>,
        /// Effort level for the call. Codex can also use ultra on a model that reports it.
        #[arg(long)]
        effort: Option<String>,
        /// low, standard or high: sets max_context, reply lines, effort and timeout together.
        /// --effort and --timeout still win; an effort the agent does not support is left out.
        #[arg(long, value_name = "NAME")]
        preset: Option<roomia_core::call_policy::CallPreset>,
        /// Context token limit for this call only; 0 means no limit.
        #[arg(long, value_name = "TOKENS")]
        max_context: Option<u64>,
        /// With --continue naming a job over max_context, start again with a summary.
        #[arg(long)]
        fresh: bool,
        /// Expected duration in minutes, used for quota sizing.
        #[arg(long, value_name = "MINUTES")]
        estimate: Option<f64>,
        /// Override the 5 h sizing prediction. The cap still applies.
        #[arg(long)]
        override_quota_prediction: bool,
        /// Forbid writes to the workspace and room for this call.
        #[arg(long)]
        read_only: bool,
        /// Use a separate Git worktree for a writing call. Pass false to use the room checkout.
        #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true")]
        worktree: Option<bool>,
        /// Do not ask for the report: the reply is for a program to parse. The prompt keeps the
        /// reply footer and the job's session note is filed with `report: off`.
        #[arg(long)]
        no_report: bool,
        /// Stop the call after this long without CLI output. Longer than the role's default
        /// time limit (15m for intern, 60m for junior and senior) needs --caps-reason.
        #[arg(long, value_name = "DURATION", value_parser = parse_cli_timeout)]
        timeout: Option<Duration>,
        /// File or folder the job is to write. Repeatable. New files in a job checkout are
        /// committed only inside these; others hold the merge for your review.
        #[arg(long = "path", value_name = "PATH")]
        paths: Vec<String>,
        /// Workspace file or folder the job may edit. Repeatable. A junior or senior call is
        /// refused without --edit, --move or --read (a read-only call passes --read;
        /// --continue and --from-saved take the earlier job's). Intern calls need none.
        #[arg(long = "edit", value_name = "PATH")]
        edit: Vec<String>,
        /// Workspace file or folder the job may move or rename. Repeatable.
        #[arg(long = "move", value_name = "PATH")]
        moved: Vec<String>,
        /// Workspace file or folder the job may only read. Repeatable.
        #[arg(long = "read", value_name = "PATH")]
        read: Vec<String>,
        /// For a senior call: a shell command the agent is expected to run, as a prefix with a
        /// trailing * such as "cargo fmt*". Repeatable. A senior call with neither this nor
        /// --shell-free runs as junior when the agent accepts junior.
        #[arg(long = "expected-shell", value_name = "PATTERN")]
        expected_shell: Vec<String>,
        /// Instead of --expected-shell: a one-line reason for open investigation with no list.
        #[arg(long, value_name = "REASON", conflicts_with = "expected_shell")]
        shell_free: Option<String>,
        /// Return at once and run the call in the background.
        #[arg(long)]
        background: bool,
        /// Resume the latest session or the session of a specific job.
        #[arg(long = "continue", num_args = 0..=1, default_missing_value = "true", value_name = "JOB|true|false")]
        continuation: Option<Continue>,
        /// Read-only call that keeps its chair for follow-up turns. With --continue naming a
        /// job it sends the next turn to that job's open conversation.
        #[arg(long)]
        conversation: bool,
        /// Why a follow-up turn past the conversation's round-trip limit is needed. Required for
        /// that approval when the conversation's on_limit is ask; opens a 60 s approval card in
        /// the Roomia app.
        #[arg(long)]
        conversation_reason: Option<String>,
        /// Start the job checkout from the saved work of a job stopped at a limit. Separate
        /// from --continue, which only picks the session. Refused when the job has no saved work.
        #[arg(long, value_name = "JOB")]
        from_saved: Option<String>,
        /// Worker folder a Claude or Codex agent runs with (instructions, permissions, MCP
        /// servers, skills): .roomia/workers/NAME, else workers/NAME in roomia's config folder.
        /// Without it the call uses the folder of its role, else `default`.
        #[arg(long, value_name = "NAME")]
        worker: Option<String>,
        /// Hours the leader expects its session to go on; kept with the job.
        #[arg(long, value_name = "HOURS", value_parser = parse_session_hours)]
        session_hours: Option<f64>,
        /// Optional. Use PLAN_ID:TASK to link the call to a plan task. See roomia plan dispatch.
        #[arg(long, value_name = "PLAN_ID:TASK|none")]
        plan: Option<String>,
        /// Explain the delegation. Optional; kept with the job.
        #[arg(long)]
        reason: Option<String>,
        /// Check the call without starting it and print what would happen as JSON: every
        /// refusal, the approvals it would ask, preflight and the capability contract.
        #[arg(long)]
        dry_run: bool,
    },
    /// Show how long jobs take per agent and role, and the margin learned from overruns.
    Estimates {
        #[command(subcommand)]
        action: Option<EstimatesAction>,
    },
    /// Show recorded model usage in this room, or in all rooms.
    Cost {
        /// Only include entries from this long ago, such as 24h.
        #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
        since: Option<Duration>,
        /// Group the table by job (default) or agent; with --all-rooms, by room (default) or
        /// account.
        #[arg(long, value_enum)]
        by: Option<cost::CostBy>,
        /// Total every registered room's jobs and ended leader sessions, 24h and all time.
        #[arg(long, conflicts_with = "since")]
        all_rooms: bool,
    },
    /// Show which agent routing would pick for a task.
    Route {
        /// Task text to route.
        #[arg(allow_hyphen_values = true)]
        task: String,
        /// Kind of work (review, explain, ...): only agents listing it in `routes` are eligible.
        #[arg(long)]
        kind: Option<String>,
        /// Hours the leader expects its session to go on, for the cost estimate.
        #[arg(long, value_name = "HOURS", value_parser = parse_session_hours)]
        session_hours: Option<f64>,
    },
    /// Propose a split of a goal into tasks that touch different files, then dispatch it. The
    /// plan is advisory: ask again, or ignore it and call agents by hand.
    Plan {
        #[command(subcommand)]
        action: PlanAction,
    },
    /// The room vault: notes about the project kept in the room.
    Vault {
        #[command(subcommand)]
        action: VaultAction,
    },
    /// Write a note about the project.
    Note {
        #[command(subcommand)]
        action: NoteAction,
    },
    /// The leader's session notes in the vault.
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
    /// Run queued backlog jobs in this room (Linux only), or manage the logins that called
    /// Claude and Codex agents use.
    #[command(args_conflicts_with_subcommands = true)]
    Worker {
        #[command(subcommand)]
        action: Option<WorkerAction>,
        /// Run one job and exit instead of waiting for more.
        #[arg(long)]
        once: bool,
        /// Stop after this many hours.
        #[arg(long, value_name = "H")]
        max_hours: Option<f64>,
    },
    /// Add, approve or list backlog jobs.
    Backlog {
        #[command(subcommand)]
        command: BacklogAction,
    },
    /// Inspect the local model server.
    Local {
        #[command(subcommand)]
        command: LocalAction,
    },
    /// The leader's mailbox: job and spend notices roomia delivers to it.
    Mail {
        #[command(subcommand)]
        command: MailAction,
    },
    /// List occupied chairs, finished markers, and queued jobs; or manage job threads.
    Jobs {
        /// Print the jobs as JSON.
        #[arg(long)]
        json: bool,
        /// Wait until this job finishes without marking its result read; read it with job_result.
        #[arg(long, value_name = "CHAIR|ID")]
        wait_finish: Option<String>,
        /// Also return as soon as the agent stops and its provisional reply and diff can be
        /// read (not tested, not on the room branch).
        #[arg(long, requires = "wait_finish")]
        provisional: bool,
        /// Limit how long to wait for the job.
        #[arg(
            long,
            value_name = "DURATION",
            requires = "wait_finish",
            value_parser = parse_cli_timeout
        )]
        timeout: Option<Duration>,
        #[command(flatten)]
        history: jobs_history::Filters,
        #[command(subcommand)]
        action: Option<JobsAction>,
    },
    /// Show who wrote each line of a file: git blame with the agent, model and job, as the app's
    /// Project tab does. Lines without a Roomia mark show the git author.
    Blame {
        /// File in the room's workspace, from the current folder.
        file: PathBuf,
    },
    /// Inspect a job, cancel it, wait for its result, print its log, or free the chair its
    /// result shows in.
    Job {
        /// Job id, or `cancel`, `wait`, `log` or `dismiss`.
        #[arg(value_name = "CHAIR|ID|cancel|wait|log|dismiss")]
        id: String,
        /// Id of the job to cancel, wait for, print the log of or dismiss. `dismiss` frees the
        /// chair a finished job still shows in; an unread result stays unread for the leader.
        #[arg(
            value_name = "CHAIR|ID",
            required_if_eq_any([("id", "wait"), ("id", "log"), ("id", "dismiss")])
        )]
        target: Option<String>,
        /// With `cancel`, instead of an id: cancel every running, waiting and queued job of this
        /// room.
        #[arg(long, conflicts_with_all = ["target", "recover", "timeout", "until"])]
        all: bool,
        /// More jobs to wait for (wait only).
        #[arg(value_name = "ID")]
        more: Vec<String>,
        /// Limit how long to wait for a job.
        #[arg(long, value_name = "DURATION", value_parser = parse_cli_timeout)]
        timeout: Option<Duration>,
        /// With several jobs: return when the first finishes, or when all have.
        #[arg(long, value_enum, value_name = "first|all")]
        until: Option<WaitUntil>,
        /// Print the Git steps to recover the job's kept checkout by hand. They are for
        /// people and stay out of the job's text.
        #[arg(long, conflicts_with_all = ["target", "timeout", "until"])]
        recover: bool,
        /// Print a job as JSON, as when the output is not a terminal.
        #[arg(long)]
        json: bool,
        /// With `log`: keep printing until the job ends.
        #[arg(long, conflicts_with_all = ["all", "recover"])]
        follow: bool,
        /// With `log`: print the log file as it is, not as a conversation.
        #[arg(long, conflicts_with_all = ["all", "recover"])]
        raw: bool,
    },
    /// Run a job in this process (internal).
    #[command(hide = true)]
    JobRun {
        /// Job id to run.
        id: String,
    },
    /// Propose test commands for the workspace.
    Tests {
        #[command(subcommand)]
        action: TestsAction,
    },
    /// List the language files roomia reads (built in, your config folder, this room), where
    /// each came from and any file that was skipped and why. See docs/languages.md.
    Languages {
        #[command(subcommand)]
        action: Option<LanguagesAction>,
    },
    /// Manage and run Roomia plugins.
    Plugin {
        #[command(subcommand)]
        action: plugin::Action,
    },
    /// Guarded local Git commands (commit, fetch, push) with JSON output.
    Project {
        #[command(subcommand)]
        action: project_cmd::Action,
    },
    /// Run the room's check ([tests] commands for the changed paths) and print a short digest
    /// of the failures. Exits 1 when it fails and 2 when it could not run.
    Check {
        /// Checkout to check; defaults to the room's workspace.
        #[arg(long, value_name = "DIR")]
        dir: Option<PathBuf>,
        /// Pick the commands from the paths changed since this revision (default: HEAD and
        /// untracked files).
        #[arg(long, value_name = "REV")]
        base: Option<String>,
    },
    /// Show the leader inbox (unread events), or drop them all with --clear.
    Inbox {
        /// Move the cursor to the end of the event log and print how many events were dropped.
        #[arg(long)]
        clear: bool,
    },
    /// List leftover job worktrees and their state, or remove one job's retained checkout.
    #[command(args_conflicts_with_subcommands = true)]
    Worktrees {
        /// Remove clean, merged worktrees from accepted jobs or jobs with no record.
        #[arg(long)]
        clean: bool,
        #[command(subcommand)]
        action: Option<WorktreesAction>,
    },
    /// Manage merges of job worktrees.
    Merge {
        #[command(subcommand)]
        action: MergeAction,
    },
    /// Show quota readings for the accounts.
    Quota {
        /// Only this agent or account; all accounts when omitted.
        agent: Option<String>,
        /// Make a minimal paid call on each Claude account whose reading is 30 minutes old or more.
        #[arg(long)]
        refresh: bool,
        /// With --refresh, refresh every Claude and Codex account now, even when its reading is newer
        /// than 30 minutes. Each Claude account costs one minimal paid call.
        #[arg(long, requires = "refresh")]
        force: bool,
        /// Clear an OpenCode provider's limit mark, for example after adding credits. Only the
        /// accounts of the named agent when one is given.
        #[arg(long, value_name = "PROVIDER", conflicts_with_all = ["refresh", "force"])]
        clear_provider: Option<String>,
    },
    /// List the notes of the tested models, from the result files on this computer.
    #[command(args_conflicts_with_subcommands = true)]
    Scores(scores_cmd::Args),
    /// Print the leader's posture and briefing, as MCP gives it on connect.
    Briefing {
        /// The leader's CLI (claude, codex, agy...); defaults to claude inside Claude Code.
        #[arg(long)]
        leader: Option<String>,
    },
    /// Serve the room's MCP tools on stdin and stdout.
    Mcp {
        /// Print the standing leader instructions for a client startup hook.
        #[arg(long, conflicts_with = "claude_channel")]
        print_instructions: bool,
        #[command(flatten)]
        channel: providers::claude_code::job_channel::Flags,
    },
    /// Open an interactive leader session on ACCOUNT (claude, codex, opencode, copilot, agy, devin
    /// or an extra account such as claude2) with roomia's MCP server for this room. A Claude or
    /// Codex account runs in its interactive config dir (`~/.SERVICE-NAME` or its first alias), not
    /// the one jobs use. For agy, Roomia registers its MCP server before starting the session.
    Lead {
        /// Account to start the leader session for (claude, codex, opencode, copilot, agy, devin or an extra account).
        account: String,
        /// Turn off background job notices for this leader session.
        #[arg(long)]
        no_job_notifications: bool,
        /// Resume a session of ACCOUNT instead of starting a new one: by its id, or without one
        /// from the program's own list where it has one (Codex).
        #[arg(long, value_name = "SESSION", num_args = 0..=1, default_missing_value = "")]
        resume: Option<String>,
        /// With --resume: resume a copy under a new session id, leaving the original as it is.
        #[arg(long, requires = "resume")]
        fork: bool,
        /// End the room's running leader of ACCOUNT and resume its session here. Only the user,
        /// from their own terminal.
        #[arg(long, conflicts_with_all = ["resume", "fork"])]
        take_over: bool,
        /// Extra arguments for the CLI, after `--`.
        #[arg(last = true)]
        args: Vec<String>,
    },
    /// End or switch a leader session of this room.
    Leader {
        #[command(subcommand)]
        action: LeaderAction,
    },
    /// Check for a new release, as the app's About page does.
    Update {
        #[command(subcommand)]
        action: UpdateAction,
    },
    /// List and show the desktop app's crash reports.
    Crash {
        #[command(subcommand)]
        action: CrashAction,
    },
    /// Print or run an interactive session for an agent. For Claude and Codex use call --continue.
    Open {
        /// Agent or account to open.
        #[arg(value_parser = parse_agent_name)]
        agent: String,
        /// Run the session in this terminal.
        #[arg(long, hide = true)]
        run: bool,
    },
}

pub(crate) fn parse_agent_name(name: &str) -> Result<String, String> {
    if name == "auto" || roomia_core::route::valid_agent_name(name) {
        Ok(name.to_owned())
    } else {
        Err(format!(
            "invalid agent name {name}; use lowercase letters, digits and -"
        ))
    }
}

fn parse_category(name: &str) -> Result<roomia_core::scores::Category, String> {
    serde_json::from_value(name.into())
        .map_err(|_| format!("{name} is not build, analyze, document or plan"))
}

fn parse_level(level: &str) -> Result<roomia_core::scores::Level, String> {
    level
        .parse::<u8>()
        .map_err(|_| format!("level {level} is not 1, 2 or 3"))?
        .try_into()
}

fn parse_cli_timeout(value: &str) -> Result<Duration> {
    if let Ok(seconds) = value.parse::<u64>() {
        anyhow::ensure!(seconds > 0, "timeout must be positive");
        return Ok(Duration::from_secs(seconds));
    }
    parse_duration(value)
}

fn parse_session_hours(value: &str) -> Result<f64> {
    let hours: f64 = value.parse().context("session hours must be a number")?;
    anyhow::ensure!(
        hours.is_finite() && hours > 0.0,
        "session hours must be positive"
    );
    Ok(hours)
}
