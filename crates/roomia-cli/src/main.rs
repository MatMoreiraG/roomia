use std::{
    env, fs,
    io::{self, IsTerminal},
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result};
use chrono::Utc;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};
use roomia_core::{
    adapter::Config,
    adapters::Local,
    call_approval,
    call_policy::{Continue, RoomPolicy, parse_duration},
    instances as core_instances,
    jobs::{Dismissal, Jobs, Reviewer, Status as JobStatus},
    leader_switch,
    names::Names,
    quota::Budgets,
    registry::RoomPaths,
    roles,
    room::Room,
    room_data,
    route::{Decision, Settings, Tier, register_instance, unlink_instance},
    settings::{ApprovalTimeout, Approvals, SettingsFile},
    trust,
    view::{Mode as ViewMode, Options as ViewOptions, RoomEntry, RoomView, RoomsIndex},
    worker,
};

pub use roomia_core::instances::{Agent, executable};

mod account;
mod app_parity;
mod blame_cmd;
mod briefing;
mod calls;
mod choices;
mod cost;
mod desktop;
mod handoff;
mod instances;
mod jobs_history;
mod languages;
mod lead;
mod lesson_log;
mod manual;
mod mcp;
mod menu;
mod plan;
mod plugin;
mod preflight;
mod profiles;
mod prompt_check;
mod providers;
mod sandbox_cmd;
mod scores_cmd;
mod scores_send;
mod scores_test;
mod statusline;
mod vault;

use instances::InstanceLogin;

#[derive(Parser)]
#[command(
    name = "roomia",
    about = "Run AI agents in a shared room",
    version = env!("ROOMIA_CLI_VERSION")
)]
struct Cli {
    /// Room folder to use instead of the nearest one.
    #[arg(long, global = true)]
    room: Option<PathBuf>,
    #[command(subcommand)]
    command: Action,
}

// The optional fields of `roomia call`; each one is added to the prompt under its own label.
// Not a doc comment: clap could take it as the help of the command that flattens this.
#[derive(clap::Args)]
struct BriefArgs {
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
enum Action {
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
    /// List, show, compare and switch room profiles; change a setting the profile lets the
    /// leader change.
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
    /// Trust a workspace or list trusted workspaces.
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
        #[arg(long)]
        model: Option<String>,
        /// Kind of task the menu of models is for: build, analyze, document or plan.
        #[arg(long, value_name = "KIND", value_parser = parse_category)]
        category: Option<roomia_core::scores::Category>,
        /// Size of the task for the menu: 1 (up to 15 minutes of a skilled person), 2 (an hour)
        /// or 3 (four hours).
        #[arg(long, value_name = "1|2|3", value_parser = parse_level)]
        level: Option<roomia_core::scores::Level>,
        /// Page of the menu to print.
        #[arg(long, value_name = "N", conflicts_with = "model")]
        menu_page: Option<usize>,
        /// One or two lines explaining why this model and effort are needed. Required when the
        /// call names a model or an effort (a preset's effort included) not marked direct for the
        /// account; refused without it. Kept with the job.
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
    /// Show recorded model usage in this room.
    Cost {
        /// Only include entries from this long ago, such as 24h.
        #[arg(long, value_name = "DURATION", value_parser = parse_duration)]
        since: Option<Duration>,
        /// Group the table by job or by agent.
        #[arg(long, value_enum, default_value = "job")]
        by: cost::By,
    },
    /// Show which agent routing would pick for a task.
    Route {
        /// Task text to route.
        #[arg(allow_hyphen_values = true)]
        task: String,
        /// Require the light, medium, or heavy routing tier.
        #[arg(long)]
        tier: Option<Tier>,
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
    /// List occupied chairs, finished markers, and queued jobs.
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

// What `roomia rooms delete` removes. Not a doc comment, as on `BriefArgs`.
#[derive(clap::Args)]
struct DeleteArgs {
    /// Only remove the room from the list, at once; its folder and all its data stay.
    #[arg(long, conflicts_with_all = ["list_entry", "settings", "sessions", "jobs", "vault"])]
    forget_only: bool,
    /// Remove the room's entry in the rooms list.
    #[arg(long)]
    list_entry: bool,
    /// Reset room settings: room.toml (all but where the project is), routing.toml, the
    /// profile difference and log, the trust record and the usage history.
    #[arg(long)]
    settings: bool,
    /// Delete the saved leader sessions and leader history.
    #[arg(long)]
    sessions: bool,
    /// Delete job records, logs and kept job checkouts.
    #[arg(long)]
    jobs: bool,
    /// Delete vault notes, memory graph, minutes and deliverables.
    #[arg(long)]
    vault: bool,
    /// Remove the chosen parts. Without it they are only printed.
    #[arg(long)]
    yes: bool,
}

#[derive(Subcommand)]
enum RoomsAction {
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
enum SettingsAction {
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
enum ThemeAction {
    /// List the default theme and the files in the themes folder; * marks the one in use.
    List,
    /// Print the theme in use: its name, file and contents.
    Show,
    /// Use a theme from `roomia theme list` (`default` is theme.toml). Only the user, from their
    /// own terminal.
    Set { name: String },
}

#[derive(Subcommand)]
enum HardwareAction {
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
enum RoomSettingAction {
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
enum ProfileAction {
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
enum LessonAction {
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
enum TestsAction {
    /// Print the detected [tests] block.
    Detect {
        /// Add detected commands to room.toml, keeping existing commands.
        #[arg(long)]
        write: bool,
    },
}

#[derive(Subcommand)]
enum LanguagesAction {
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

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum WaitUntil {
    First,
    All,
}

#[derive(Subcommand)]
enum PlanAction {
    /// Split GOAL over PATHS (files or folders): tasks with disjoint paths run together,
    /// overlapping ones in order. No model call and nothing is dispatched.
    Propose {
        /// Goal to split into tasks.
        #[arg(allow_hyphen_values = true)]
        goal: String,
        /// Files or folders the tasks must not share.
        #[arg(required = true)]
        paths: Vec<String>,
        /// Use the light, medium, or heavy routing tier for the tasks.
        #[arg(long)]
        tier: Option<Tier>,
        /// Kind of work (review, explain, ...): only agents listing it in `routes` are eligible.
        #[arg(long)]
        kind: Option<String>,
        /// Most tasks to split into (default: the room's chairs).
        #[arg(long, value_name = "N")]
        max_tasks: Option<usize>,
    },
    /// Start the plan's ready tasks in the background, each in its own checkout. Run again once
    /// earlier tasks land to start the ones ordered after them.
    Dispatch {
        /// Plan id to dispatch.
        id: String,
        /// Only these task numbers (repeatable).
        #[arg(long = "task", value_name = "N")]
        tasks: Vec<usize>,
        /// Use another agent for a task, as N=AGENT (repeatable).
        #[arg(long = "agent", value_name = "N=AGENT", value_parser = parse_task_agent)]
        agents: Vec<(usize, String)>,
    },
    /// Show where each task of a plan stands, with one summary line.
    Status {
        /// Plan id to show.
        id: String,
    },
}

#[derive(Subcommand)]
enum VaultAction {
    /// Create the room's vault and its git repository, or add what is missing.
    Init {
        /// Do not update the workspace instruction files.
        #[arg(long = "no-instructions")]
        no_instructions: bool,
    },
    /// List the active notes anchored at PATH (a file, or a folder for everything under it),
    /// best first, flagging the ones whose code may have changed.
    Notes {
        /// A file or folder, relative to the current folder inside the workspace, else to the
        /// workspace.
        path: PathBuf,
    },
    /// Show what a file or note affects: the files that import it, its tests, the commands a
    /// job runs for it, the tied decisions and problems, and the notes linking to its note.
    /// No model call.
    Affects {
        /// A workspace file, or a note's name or vault path.
        path: PathBuf,
    },
    /// Statements about the code, each stored with the lines that prove it. No model call.
    Claim {
        #[command(subcommand)]
        action: ClaimAction,
    },
    /// Print the vault's folder.
    Path,
    /// Open the vault in Obsidian, or say how to add it there first.
    Open,
    /// Show vault pointer and draft metrics and whether any threshold is crossed.
    Stats,
    /// Check the vault's notes for broken links, orphans and duplicates. Read-only;
    /// `--strict` exits non-zero when any check fails.
    Lint {
        /// Exit non-zero when any check fails.
        #[arg(long)]
        strict: bool,
        /// Print the lint report as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Write `vault-inventory.json` in the room: files, modules, commands, MCP tools, settings,
    /// screens and programs of the workspace.
    Inventory,
    /// Make stub notes, maps, the Start page and agent pages from `vault-inventory.json`
    /// (run `vault inventory` first). Without `--apply` nothing is written.
    Scaffold {
        /// Write the notes and commit them as `roomia`.
        #[arg(long)]
        apply: bool,
    },
    /// Move an old vault to the new layout: `knowledge/`, `open/` and `log/` notes go to
    /// `concepts/`, `problems/`, `decisions/`, `sessions/` and `bulletin/`. Without `--apply`
    /// nothing is moved.
    Migrate {
        /// Move the notes and commit them as `roomia`.
        #[arg(long)]
        apply: bool,
    },
    /// Write the day pages (`bulletin/`) and agent pages (`agents/`) again from the sessions.
    Rebuild,
    /// Link mentions of note names into `[[wikilinks]]` with the vault's term table. Without
    /// `--apply` nothing is written.
    Link {
        /// Write the links and commit them as `roomia`.
        #[arg(long)]
        apply: bool,
    },
    /// Compare `vault-inventory.json` with the notes: missing, stub, brief and written per
    /// kind. `--strict` exits non-zero below `[vault] min_coverage` or with missing notes.
    Coverage {
        /// Limit the count to files and modules under PATH.
        #[arg(long, value_name = "PATH")]
        only: Option<String>,
        /// Exit non-zero when coverage is below `[vault] min_coverage` or anything is missing.
        #[arg(long)]
        strict: bool,
    },
    /// Write the prose of stub and queued notes with cheap agents: batches by source folder
    /// (at most 3,000 source lines and 8 notes; large files as outlines), one read-only job per
    /// batch routed to the agents listing `routes = ["vault"]`, each reply validated before it
    /// is filed and failed notes retried once on another agent, within `[vault]
    /// garden_daily_tokens`. Without `--apply` only the batches are shown; `--auto` starts
    /// only the batches the queue makes by itself.
    Garden {
        /// Show the batches and the day's budget; nothing is sent (the default).
        #[arg(long, conflicts_with = "apply")]
        plan: bool,
        /// Call the gardeners and file their notes.
        #[arg(long)]
        apply: bool,
        /// Only notes whose source is under PATH (a file or folder of the workspace).
        #[arg(long, value_name = "PATH")]
        only: Option<PathBuf>,
        /// Print the prompt batch N (1 is the first listed) would send; nothing is sent.
        #[arg(long, value_name = "N", conflicts_with = "apply")]
        packet: Option<usize>,
        /// Only the first N notes: notes whose source changed since their last write or review
        /// and critical notes first, then the others, the oldest first in each group.
        #[arg(long, value_name = "N")]
        count: Option<usize>,
        /// Gardener each batch goes to first, one of those listing `routes = ["vault"]`;
        /// without it routing picks.
        #[arg(long)]
        agent: Option<String>,
        /// Model that gardener writes with; without it the CLI uses its own. A retry on another
        /// agent names none.
        #[arg(long, requires = "agent")]
        model: Option<String>,
        /// Start only the batches the queue makes by itself: the first batch of each source
        /// folder with enough queued notes, within the free chairs and the day's tokens.
        /// Does nothing while `garden_daily_tokens` is 0.
        #[arg(
            long,
            conflicts_with_all = ["plan", "apply", "only", "packet", "count", "agent", "model"]
        )]
        auto: bool,
    },
    /// Review the notes never reviewed or changed since their last review, one read-only job
    /// per note, in the garden's order (changed and critical first, oldest first). A score of 7
    /// or more sets `verified_by`; under 5 queues the note again. Without `--apply` only the
    /// counts are shown.
    Review {
        /// Call the reviewer and file the scores in vault-reviews.jsonl.
        #[arg(long)]
        apply: bool,
        /// Only the first N pending notes (all when omitted).
        #[arg(long, value_name = "N")]
        count: Option<usize>,
        /// Agent or account to review with; auto routes by `kind = "review"`.
        #[arg(long)]
        agent: Option<String>,
        /// Model to review with; without it the CLI uses its own.
        #[arg(long)]
        model: Option<String>,
    },
    /// Write the wiki pages of chosen parts of the project: one read-only job per planned call,
    /// claims filed from the replies, going on from where an earlier run ended. Refused while the
    /// wiki is off. Without `--apply` only the calls left are shown.
    Explain {
        /// A part as the app lists it: a crate folder, a top folder, or `.` for the files at the
        /// root. May be repeated.
        #[arg(long = "part", value_name = "PART", required_unless_present_any = ["auto", "list"])]
        parts: Vec<String>,
        /// List the parts with their state (never done, up to date, or out of date and for how
        /// long) and estimated tokens. No model call.
        #[arg(
            long,
            conflicts_with_all = [
                "parts", "apply", "agent", "model", "language", "parallel", "stop_on_stdin", "auto"
            ]
        )]
        list: bool,
        /// Call the agent and write the pages.
        #[arg(long, requires = "agent")]
        apply: bool,
        /// Agent or account that writes.
        #[arg(long)]
        agent: Option<String>,
        /// Model that writes, instead of the one the agent uses when none is named.
        #[arg(long, requires = "agent")]
        model: Option<String>,
        /// Language of the pages instead of the app's language setting.
        #[arg(long)]
        language: Option<String>,
        /// Maximum simultaneous writer calls (1 to 8).
        #[arg(long, value_name = "N", default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=8), conflicts_with = "auto")]
        parallel: u8,
        /// Stop after the running calls once a line or the end arrives on standard input.
        #[arg(long = "stop-on-stdin", hide = true)]
        stop_on_stdin: bool,
        /// Refresh the parts queued by landed jobs, using `[vault] wiki_agent` (or the default
        /// cheap agent). Does nothing while `[vault] wiki` or `[vault] wiki_auto_update` is off.
        #[arg(
            long,
            hide = true,
            conflicts_with_all = ["parts", "apply", "agent", "model", "stop_on_stdin"]
        )]
        auto: bool,
    },
    /// Look a term up in the vault: up to 5 notes with path, type, status, staleness, markers,
    /// summary and the start of their first section, at most 600 bytes. Notes the term names
    /// come first, then notes containing it.
    Find {
        /// A note name, path, alias or any text; several words are joined with spaces.
        #[arg(required = true, num_args = 1.., value_name = "TERM")]
        term: Vec<String>,
        /// Print every match, not only 5, with no byte limit.
        #[arg(long)]
        all: bool,
    },
    /// List session notes, newest first, one line each.
    Log {
        /// Only sessions of this agent id, account or leader.
        #[arg(long, value_name = "AGENT")]
        agent: Option<String>,
        /// Only sessions mentioning this note, path or term (resolved through the term table).
        #[arg(long, value_name = "NAME")]
        about: Option<String>,
        /// Only sessions with this outcome, such as `failed` or `merged`.
        #[arg(long, value_name = "OUTCOME")]
        outcome: Option<String>,
        /// Only sessions started on or after this date (`YYYY-MM-DD`).
        #[arg(long, value_name = "DATE")]
        since: Option<String>,
    },
}

#[derive(Subcommand)]
enum ClaimAction {
    /// File a claim that quotes workspace lines and print its id. For the leader or user.
    Add {
        /// The statement, in one line.
        text: String,
        /// Lines that prove it, as FILE:FIRST or FILE:FIRST-LAST; repeat for more.
        #[arg(long, value_name = "FILE:FIRST[-LAST]", required = true)]
        lines: Vec<String>,
    },
    /// List the stored claims, without checking them.
    List,
    /// Say for each claim whether it is current or needs a look, with the reason.
    Check {
        /// Claim ids; all claims when omitted.
        #[arg(value_name = "ID")]
        ids: Vec<String>,
    },
    /// Show the claims that quote a line, also after the line moved.
    At {
        /// The line, as FILE:LINE.
        #[arg(value_name = "FILE:LINE")]
        place: String,
    },
}

#[derive(Subcommand)]
enum NoteAction {
    /// Write a note to the vault, or fill the current job's draft.
    New {
        /// One of decision, problem, concept, command, setting, screen or program; the old
        /// how, trap, rule, issue and tool are still accepted.
        #[arg(value_name = "TYPE")]
        kind: String,
        /// One-line summary of the note.
        summary: String,
        /// Workspace paths, optionally followed by #needle.
        #[arg(long, num_args = 1.., value_name = "PATH")]
        paths: Vec<String>,
        /// Rule scope (for example `room`).
        #[arg(long)]
        scope: Option<String>,
        /// The name of what the note is about (the term, command as typed, `table (file)`,
        /// screen label or program); required for every type but decision and problem, which
        /// are named after their summary.
        #[arg(long, value_name = "NAME")]
        title: Option<String>,
        /// Another name the linker should match; repeat for more.
        #[arg(long = "alias", value_name = "NAME")]
        aliases: Vec<String>,
    },
    /// Add a stamped comment to a note.
    Comment {
        /// Note slug.
        slug: String,
        /// Comment text.
        text: String,
    },
    /// Confirm that a note still holds at the current project commit.
    Ok {
        /// Note slug.
        slug: String,
    },
    /// Mark a note wrong or outdated.
    Mark {
        /// Note slug.
        slug: String,
        /// New status for the note.
        status: String,
        /// Why the note is marked.
        #[arg(long)]
        reason: Option<String>,
    },
    /// Create a note of your own under user/ and print its path (user only).
    NewUser {
        /// Names the file and heads the note; without it the name comes from the time.
        title: Option<String>,
        /// Take the note's text from this file.
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
    },
    /// Copy a note to one of your notes under user/ and print its path (user only).
    Copy {
        /// Note name or vault path.
        name: String,
    },
    /// Replace the text of one of your notes under user/ (user only).
    Edit {
        /// Note name or vault path (`user/NAME.md`).
        slug: String,
        /// Read the new text from this file instead of standard input.
        #[arg(long, value_name = "PATH")]
        file: Option<PathBuf>,
    },
    /// Move one of your notes under user/ to the vault's .trash/ (user only).
    Delete {
        /// Note name or vault path (`user/NAME.md`).
        slug: String,
    },
    /// List decision and problem notes, one line each: status, slug and summary.
    List {
        /// Only notes with this status (for example `proposed`).
        #[arg(long, value_name = "STATUS")]
        status: Option<String>,
    },
    /// Accept or reject decisions or rules, or close issues (leader only). Takes one or more
    /// slugs followed by the new status: `note status A B C accepted`.
    Status {
        /// Note slugs, then the new status as the last word.
        #[arg(required = true, num_args = 2.., value_name = "SLUG... STATUS")]
        args: Vec<String>,
    },
}

#[derive(Subcommand)]
enum SessionAction {
    /// Write the leader's session note: what happened since the previous one. Roomia adds the
    /// number, dates, leader, run and the jobs this leader run dispatched. Give at least one
    /// section.
    Note {
        /// What the person asked.
        #[arg(long, value_name = "TEXT")]
        asked: Option<String>,
        /// What was done and why.
        #[arg(long, value_name = "TEXT")]
        done: Option<String>,
        /// What went wrong, the leader's own mistakes included.
        #[arg(long, value_name = "TEXT")]
        went_wrong: Option<String>,
        /// What was learned.
        #[arg(long, value_name = "TEXT")]
        learned: Option<String>,
        /// Decisions taken, with the alternative rejected.
        #[arg(long, value_name = "TEXT")]
        decisions: Option<String>,
        /// What is left pending.
        #[arg(long, value_name = "TEXT")]
        left: Option<String>,
    },
}

fn parse_task_agent(value: &str) -> Result<(usize, String), String> {
    let (n, agent) = value
        .split_once('=')
        .ok_or_else(|| format!("expected N=AGENT, got {value}"))?;
    let n = n
        .trim()
        .parse()
        .map_err(|_| format!("invalid task number in {value}"))?;
    Ok((n, parse_agent_name(agent.trim())?))
}

#[derive(Subcommand)]
enum WorktreesAction {
    /// Delete a job's checkout, private repository and starting ref, after confirmation.
    Remove {
        /// The job ID, as `roomia worktrees` lists it.
        #[arg(value_name = "JOB_ID")]
        id: String,
        /// Delete without asking.
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum MergeAction {
    /// Read the diff and receipt of a job waiting for leader review, or of a landed one.
    Review { id: String },
    /// Mark a job reviewed, before or after it landed. The mark is the user's when run from
    /// their own terminal, else the leader's. It approves and lands nothing.
    MarkReviewed {
        id: String,
        /// The receipt that merge review printed.
        #[arg(long)]
        receipt: String,
    },
    /// Approve the commit shown by merge review.
    Approve {
        id: String,
        #[arg(long)]
        receipt: String,
        #[arg(long)]
        reason: String,
        /// Changes to leave out, by the numbers merge review lists (`--drop 2,3`). The rest
        /// goes through the merge queue; the whole work stays saved on a branch.
        #[arg(long = "drop", value_delimiter = ',', value_name = "N")]
        dropped: Vec<usize>,
    },
    /// Resume the job in the same chair, checkout and session with a review note.
    SendBack {
        id: String,
        #[arg(long, required_unless_present = "line")]
        note: Option<String>,
        /// A note on one line of the diff; FILE:-LINE names a removed line. Repeatable.
        #[arg(long, num_args = 2, value_names = ["FILE:LINE", "NOTE"])]
        line: Vec<String>,
    },
    /// Free the chair and preserve the changes as saved work.
    Reject {
        id: String,
        #[arg(long)]
        reason: String,
    },
    /// Send a job waiting for your review to the leader's mailbox. Only from your own terminal.
    AskLeader {
        id: String,
        #[arg(long, default_value = "")]
        reason: String,
    },
    /// Choose what to do with a rejected job. Only from your own terminal.
    NextStep {
        id: String,
        /// redo, stronger, effort, later or leader (let the leader decide).
        step: roomia_core::jobs::NextStep,
    },
    /// Revert a landed job: a new commit that takes back only that job's changes, through the
    /// merge queue like any change. Refused when later changes overlap them. Leader or user.
    Revert {
        /// Landed job id to revert.
        id: String,
        /// Revert only these changes, by the numbers merge review lists (`--only 2,3`). The rest
        /// of the job stays.
        #[arg(long, value_delimiter = ',', value_name = "N")]
        only: Option<Vec<usize>>,
    },
    /// Re-queue a parked or blocked merge.
    Retry {
        /// Job id whose merge to retry.
        id: String,
    },
    /// Acknowledge a job whose work landed outside the merge queue, so the app and `roomia
    /// status` stop listing it (`status --all` still does; MCP `merge_ack`).
    Ack {
        /// Job id whose landing outside the queue to acknowledge.
        id: String,
        /// A short note: why the landing is fine.
        #[arg(long)]
        note: String,
        /// The job the leader fixed by hand: close it as accepted, with the hand-made diff in
        /// its note. The landing must be a hand landing.
        #[arg(long)]
        job: Option<String>,
    },
    /// Close a parked or blocked job as accepted with a reason, without landing anything
    /// (MCP `merge_close`).
    Close {
        /// Job id whose parked or blocked merge to close.
        id: String,
        /// Why nothing needs to land.
        #[arg(long)]
        reason: String,
    },
    /// Save the work of a job that failed, timed out or hit a limit: seal its kept checkout
    /// and send it through the merge queue (MCP `job_salvage`).
    Salvage {
        /// Job id to salvage.
        id: String,
    },
}

#[derive(Subcommand)]
enum EstimatesAction {
    /// Replay the room's finished jobs and rank ways to predict a job's duration by the spread
    /// of their error. Only reports; the estimator is unchanged.
    Backtest,
}

#[derive(Subcommand)]
enum ApprovalsAction {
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
enum ApprovalAnswer {
    Approve,
    Deny,
}

#[derive(Clone, Copy, ValueEnum)]
enum ApprovalPolicy {
    Allow,
    Deny,
    Ask,
}

#[derive(Subcommand)]
enum LimitsAction {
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
enum HandoffAction {
    /// Print a task block to paste into Gemini.
    Gemini {
        /// Task text to put in the handoff.
        task: String,
    },
}

#[derive(Subcommand)]
enum LeaderAction {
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
enum UpdateAction {
    /// Ask GitHub for the newest release and compare it with this build. Runs only when asked
    /// and sends what the app's check sends.
    Check,
}

#[derive(Subcommand)]
enum CrashAction {
    /// List the crash reports, newest first.
    List,
    /// Print one report; the newest without NAME.
    Show {
        /// A file name `roomia crash list` shows.
        name: Option<String>,
    },
}

#[derive(Subcommand)]
enum LeaderSwitchAction {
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

#[derive(Subcommand)]
enum BacklogAction {
    /// List queued jobs and whether they are approved.
    List,
    /// Approve a queued job so the worker may run it.
    Approve {
        /// Backlog file name to approve.
        file: String,
    },
    /// Add a job to the backlog.
    Add {
        /// Task text to queue.
        #[arg(allow_hyphen_values = true)]
        task: String,
        /// Agent to run it; auto when omitted.
        #[arg(long)]
        agent: Option<String>,
        /// Command to check the result.
        #[arg(long, allow_hyphen_values = true)]
        verify: Option<String>,
        /// Queue it again after it finishes.
        #[arg(long)]
        repeat: bool,
        /// Workspace file or folder the job may edit. Repeatable. A junior or senior agent
        /// needs --edit, --move or --read.
        #[arg(long = "edit", value_name = "PATH")]
        edit: Vec<String>,
        /// Workspace file or folder the job may move or rename. Repeatable.
        #[arg(long = "move", value_name = "PATH")]
        moved: Vec<String>,
        /// Workspace file or folder the job may only read. Repeatable.
        #[arg(long = "read", value_name = "PATH")]
        read: Vec<String>,
    },
    /// Queue the standard documentation task for the local agent for each module (a .rs path
    /// from the workspace root). The draft goes to deliverables/docs/ and is checked by
    /// scripts/check-doc.sh. `--missing` finds tracked modules under crates/*/src and app/*/src
    /// that have no draft and no queued task, and queues the longest ones, up to `--limit`
    /// (default 5).
    AddDoc {
        /// Queue undocumented modules instead of naming them.
        #[arg(long, conflicts_with = "modules")]
        missing: bool,
        /// How many undocumented modules to queue (at least 1).
        #[arg(
            long,
            default_value_t = 5,
            value_parser = clap::value_parser!(u32).range(1..)
        )]
        limit: u32,
        /// Module paths (such as src/lib.rs) to write a documentation task for.
        #[arg(required_unless_present = "missing", num_args = 1..)]
        modules: Vec<String>,
    },
}

#[derive(Subcommand)]
enum LocalAction {
    /// Exit 0 and say why when the local server is in use (a slot is processing or a roomia
    /// local job holds a chair); exit 1 when it is idle.
    Busy,
}

#[derive(Subcommand)]
enum MailAction {
    /// Print `mail N` and exit 0 as soon as unread mail is pending. After 30 seconds with
    /// no unread mail, print `no mail` and exit 1. Exit 2 when another waiter is active.
    Await,
    /// Print the unread mail and mark it read, or `no mail`.
    Read,
    /// Print the highest unread sequence number and the acknowledged watermark without
    /// marking anything read.
    Status {
        /// Print the watermarks as JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum WorkerAction {
    /// Sign an account in for its called agents, with the CLI's own login in a folder of its
    /// own. Calls then stop loading your settings, hooks, instructions and MCP servers.
    Login {
        /// A Claude or Codex account, such as claude or claude2.
        account: String,
    },
    /// List the Claude and Codex accounts and whether this login is signed in.
    Logins,
    /// Go back to the built-in instructions of a role. The global worker folder keeps its other
    /// files, and the text this replaces stays beside it as instructions.old.md.
    Reset {
        /// intern, junior, senior or default.
        name: String,
    },
}

#[derive(Subcommand)]
enum AccountAction {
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

fn parse_agent_name(name: &str) -> Result<String, String> {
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

fn route_task(
    room: &Room,
    task: &str,
    tier: Option<Tier>,
    kind: Option<&str>,
    settings: &Settings,
) -> Result<Decision> {
    let mut installed: Vec<_> = core_instances::all(room, settings)?
        .into_iter()
        .filter(|instance| instance.installed(room))
        .collect();
    // Among equals, routing keeps this order: the user's account preference, primary first.
    installed.sort_by_cached_key(core_instances::preference_rank);
    let quotas: Vec<_> = core_instances::quotas(room.path(), settings, &installed)?
        .into_iter()
        .flat_map(|group| {
            group.agents.into_iter().map(move |agent| {
                let mut quota = group.quota.clone();
                quota.agent = agent;
                quota
            })
        })
        .collect();
    let general = roomia_core::settings::SettingsFile::load_default()
        .map(|file| file.settings().clone())
        .unwrap_or_default();
    let decision =
        roomia_core::route::route(task, tier, kind, &quotas, settings, Utc::now(), || {
            Local::default().available(room)
        });
    // #218 step 2: the answer also carries the defaults a call to each ranked agent would get.
    // The policy is optional so a room whose room.toml cannot be read still routes as before.
    let policy = roles::Policy::load(room).ok();
    let decision =
        decision.map(|decision| decision.with_defaults(settings, policy.as_ref(), &general));
    // #178: an agent another room reserved stays listed with the reason but is never the pick.
    let decision = decision.and_then(|decision| {
        decision
            .with_reservations(|agent| {
                roomia_core::pin::reserved_elsewhere(room, agent)
                    .map(|reservation| reservation.reason)
            })
            .map_err(|reason| anyhow::anyhow!("{reason}"))
    });
    let hint = quotas.iter().find_map(|quota| {
        let is_agy = installed
            .iter()
            .any(|agent| agent.name() == quota.agent && agent.adapter().name() == "agy");
        quota
            .windows
            .iter()
            .find_map(|window| window.gemini_chat_hint(is_agy))
    });
    match (decision, hint) {
        (Ok(mut decision), Some(hint)) => {
            decision.reason.push_str(&format!(" · {hint}"));
            Ok(decision)
        }
        (Err(error), Some(hint)) if error.to_string().starts_with("no eligible installed") => {
            Err(anyhow::anyhow!("{error}. {hint}"))
        }
        (decision, _) => decision,
    }
}

fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_-./".contains(&byte))
    {
        arg.into()
    } else {
        format!("'{}'", arg.replace('\'', "'\"'\"'"))
    }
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

/// What `roomia check` prints, and its exit code: 0 passed, 1 failed, 2 did not run.
fn check_text(run: roomia_core::check::CheckRun) -> (String, i32) {
    use roomia_core::check::CheckRun;
    match run {
        CheckRun::Passed {
            on_retry: false,
            commands,
            ..
        } => (
            format!(
                "Check passed ({commands} command{}).",
                if commands == 1 { "" } else { "s" }
            ),
            0,
        ),
        CheckRun::Passed { on_retry: true, .. } => (
            "Check passed on the retry: a command failed once and then passed (possibly a flaky \
             test)."
                .into(),
            0,
        ),
        CheckRun::Failed { digest } => (format!("Check failed.\n{digest}"), 1),
        CheckRun::TimedOut { digest } => (format!("Check timed out.\n{digest}"), 1),
        CheckRun::Skipped(reason) => (format!("Check did not run: {reason}"), 2),
        CheckRun::Killed(reason) => (format!("Check did not finish: {reason}"), 2),
    }
}

/// [`check_text`] followed by one line per configured command the plan left out.
fn check_report(
    (run, covered): (
        roomia_core::check::CheckRun,
        Vec<roomia_core::test_runner::CoveredCmd>,
    ),
) -> (String, i32) {
    let (mut text, code) = check_text(run);
    for skipped in covered {
        text.push('\n');
        text.push_str(&skipped.line());
    }
    (text, code)
}

fn trust_path(path: Option<PathBuf>, room_path: Option<&Path>) -> Result<PathBuf> {
    match (path, room_path) {
        (Some(path), _) => Ok(path),
        (None, Some(room)) => Ok(Room::open(room)?.workspace()),
        (None, None) => Ok(env::current_dir()?),
    }
}

/// `roomia settings list [--all]`: one line per setting, grouped by file, an advanced one marked.
fn print_settings(out: &mut impl io::Write, all: bool) -> Result<()> {
    let mut file = "";
    for row in roomia_core::settings::listing(all) {
        if row.file != file {
            if !file.is_empty() {
                writeln!(out)?;
            }
            file = row.file;
            writeln!(out, "{file}")?;
        }
        let mark = if row.advanced { "  [advanced]" } else { "" };
        writeln!(
            out,
            "  {}{mark}  default: {}  {}",
            row.key, row.default, row.help
        )?;
    }
    if !all {
        writeln!(
            out,
            "\nRun `roomia settings list --all` to include advanced settings."
        )?;
    }
    Ok(())
}

fn human_command() -> Result<()> {
    anyhow::ensure!(
        env::var_os("ROOMIA_ROLE").is_none(),
        "this command requires the room leader or user"
    );
    Ok(())
}

/// Refuses a command that speaks for the user anywhere but their own terminal.
fn user_command() -> Result<()> {
    anyhow::ensure!(
        reviewer() == Reviewer::User,
        "only the user can run this, from their own terminal"
    );
    Ok(())
}

/// [`user_command`] for a command that may read its text from a pipe or a redirected file.
fn user_command_piped() -> Result<()> {
    anyhow::ensure!(
        call_approval::ensure_user(|key| env::var_os(key).is_some()).is_ok()
            && roomia_core::platform::user_terminal_piped().is_ok(),
        "only the user can run this, from their own terminal"
    );
    Ok(())
}

/// The party a review command runs as: the user only from their own terminal, outside called
/// jobs and leader sessions, as for approval requests; else the leader.
fn reviewer() -> Reviewer {
    let user = call_approval::ensure_user(|key| env::var_os(key).is_some()).is_ok()
        && roomia_core::platform::user_terminal().is_ok();
    if user {
        Reviewer::User
    } else {
        Reviewer::Leader
    }
}

/// `roomia rooms rename NAME`. The core journal moves the project folder and repairs the stores
/// it covers; the saved leader sessions are staged before it and moved once it commits. A saved
/// leader folder outside the project (the shell's folder) is kept as it is.
#[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
fn rename_room(room: &Room, name: &str) -> Result<()> {
    use roomia_core::{leaders, room_locator};

    let id = match room.id()? {
        Some(id) => id,
        None => room.enroll()?,
    };
    let location = room_locator::locate(
        &id,
        room_locator::Candidates {
            room: Some(room.path()),
            workspace: None,
        },
    )?;
    anyhow::ensure!(
        !location.moved(),
        "room {id} was moved outside Roomia from {} to {}; run `roomia rooms relink` in its new folder",
        location.recorded_room.display(),
        location.room.display()
    );
    let leaders_dir = leaders::directory()?;
    let room_id = id.to_string();
    let blocking = leaders::blocking_for(
        &leaders_dir,
        room.path(),
        Some(&room_id),
        &RoomPaths::read(),
    );
    if !blocking.is_empty() {
        let list: Vec<String> = blocking
            .iter()
            .map(|leader| format!("PID {} ({})", leader.pid, leader.program))
            .collect();
        anyhow::bail!(
            "rename deferred while a leader of this room runs: {}; end it, then rename",
            list.join(", ")
        );
    }
    // Records of leaders that already exited would defer the move; remove them as `lead` does.
    leaders::sweep(&leaders_dir);
    let target = location
        .workspace
        .parent()
        .context("the project folder has no parent")?
        .join(name);
    let new_room = match location.room.strip_prefix(&location.workspace) {
        Ok(relative) if relative.as_os_str().is_empty() => target.clone(),
        Ok(relative) => target.join(relative),
        Err(_) => location.room.clone(),
    };
    let (history, staged) = leaders::stage_history_move(
        &leaders_dir,
        room.path(),
        &new_room,
        Some(&room_id),
        Some(&location.workspace),
        Some(&target),
    )?;
    let outcome = room_locator::rename_with(
        room,
        name,
        Some(&providers::claude_code::job_channel::ClaudeChannelRename),
    )?;
    println!("Renamed workspace to {}", outcome.workspace.display());
    println!(
        "Retained worktree records repaired: {}",
        outcome.repaired_worktrees
    );
    match leaders::commit_history_move(&leaders_dir, &history, &staged) {
        Ok(()) => println!("Saved leader sessions moved: {}", staged.len()),
        Err(error) => eprintln!(
            "The room was renamed, but its saved leader sessions stayed under key {}: {error:#}",
            history.old_key
        ),
    }
    Ok(())
}

/// `roomia rooms relink`: verify the room at its current folder by its marker and directory
/// identity, adopt a move made outside Roomia when it can be verified, then move saved leader
/// sessions still kept under an earlier name.
fn relink_room(room: &Room, workspace: Option<&Path>) -> Result<()> {
    use roomia_core::room_locator;

    let id = room
        .id()?
        .context("this room has no identity marker, so there is nothing to relink")?;
    // Enrolling adopts a room whose recorded folder is gone when discovery verifies the move;
    // otherwise it refuses, keeping a copy or a room with a live job untouched.
    room.enroll()?;
    let location = room_locator::locate(
        &id,
        room_locator::Candidates {
            room: Some(room.path()),
            workspace,
        },
    )?;
    anyhow::ensure!(
        !location.moved(),
        "room {id} was moved outside Roomia: recorded at {} (project {}), found at {} (project {}), \
         but the move could not be verified. Move the folders back, then use `roomia rooms rename \
         NAME`, which renames the project inside the same parent folder",
        location.recorded_room.display(),
        location.recorded_workspace.display(),
        location.room.display(),
        location.workspace.display()
    );
    println!(
        "Room {id} is registered at {} (project {})",
        location.room.display(),
        location.workspace.display()
    );
    println!(
        "Saved leader sessions moved: {}",
        repair_leader_history(room)?
    );
    Ok(())
}

/// Move the room's saved leader sessions from its original and recorded keys to its current one.
fn repair_leader_history(room: &Room) -> Result<usize> {
    roomia_core::leaders::repair_history_located(
        &roomia_core::leaders::directory()?,
        room,
        &RoomPaths::read(),
    )
}

fn user_terminal() -> Result<()> {
    human_command()?;
    roomia_core::platform::user_terminal()?;
    Ok(())
}

/// `roomia approvals`: what the app's approval card does, from a terminal (#348). Anyone may
/// list. An answer is the user's alone: a called job or a leader session is refused by its
/// environment and by the ancestry of its terminal.
fn approvals_command(
    action: ApprovalsAction,
    room_path: &Path,
    explicit_room: Option<&Path>,
) -> Result<()> {
    let timeouts = SettingsFile::load_default()
        .map(|file| file.settings().approvals.clone())
        .unwrap_or_default();
    let names = Names::load();
    let (id, answer) = match action {
        ApprovalsAction::List => {
            let rooms = approval_rooms(room_path, explicit_room)?;
            return list_approvals(&rooms, &names, &timeouts, &mut io::stdout().lock());
        }
        ApprovalsAction::Approve { id } => (id, call_approval::Answer::Approve),
        ApprovalsAction::Deny { id } => (id, call_approval::Answer::Deny),
        ApprovalsAction::Answer {
            all: Some(decision),
            ..
        } => {
            return app_parity::answer_all(
                decision.into(),
                room_path,
                explicit_room,
                &names,
                &timeouts,
            );
        }
        ApprovalsAction::Answer { id, decision, .. } => (
            id.context("missing request id")?,
            decision.context("missing decision: approve or deny")?.into(),
        ),
        ApprovalsAction::Policy {
            account,
            kind,
            decision,
        } => {
            call_approval::ensure_user(|key| env::var_os(key).is_some())?;
            roomia_core::platform::user_terminal().context(
                "Only the user can change approval policies from their own terminal outside agent sessions",
            )?;
            let kind: call_approval::Kind =
                serde_json::from_value(serde_json::Value::String(kind))?;
            let decision = match decision {
                ApprovalPolicy::Allow => Some(ApprovalTimeout::Allow),
                ApprovalPolicy::Deny => Some(ApprovalTimeout::Deny),
                ApprovalPolicy::Ask => None,
            };
            SettingsFile::load_default()?.set_approval_policy(&account, kind, decision)?;
            println!("Updated the {} policy for {account}.", kind.name());
            return Ok(());
        }
    };
    call_approval::ensure_user(|key| env::var_os(key).is_some())?;
    let mut terminal = roomia_core::platform::user_terminal().context(
        "Only the user can answer an approval request, in their own terminal outside agent sessions",
    )?;
    let mut input = io::BufReader::new(terminal.input);
    let rooms = approval_rooms(room_path, explicit_room)?;
    answer_approval(
        &rooms,
        &id,
        answer,
        &names,
        &timeouts,
        &mut input,
        &mut terminal.output,
    )
}

/// The rooms whose requests are read: the one given with `--room`, or every registered room, as
/// in the app, and the one found from the current folder.
fn approval_rooms(room_path: &Path, explicit_room: Option<&Path>) -> Result<Vec<PathBuf>> {
    if let Some(room) = explicit_room {
        return Ok(vec![Room::open(room)?.path().to_owned()]);
    }
    let mut rooms: std::collections::BTreeSet<PathBuf> =
        RoomsIndex::read_located(true, &RoomPaths::read())?
            .rooms
            .into_iter()
            .filter(|entry| entry.exists)
            .map(|entry| roomia_platform::fs::canonicalize(&entry.room).unwrap_or(entry.room))
            .collect();
    if let Ok(room) = Room::open(room_path) {
        rooms.insert(room.path().to_owned());
    }
    Ok(rooms.into_iter().collect())
}

fn list_approvals(
    rooms: &[PathBuf],
    names: &Names,
    timeouts: &Approvals,
    out: &mut impl io::Write,
) -> Result<()> {
    let now = Utc::now();
    let mut found: Vec<_> = rooms
        .iter()
        .flat_map(|room| {
            call_approval::pending(room, now)
                .into_iter()
                .map(move |request| (room, request))
        })
        .collect();
    if found.is_empty() {
        writeln!(out, "No calls are waiting for approval.")?;
        return Ok(());
    }
    found.sort_by_key(|(_, request)| request.created);
    for (room, request) in &found {
        writeln!(out, "{}", approval_card(room, request, names, timeouts))?;
    }
    writeln!(
        out,
        "Answer in your own terminal with `roomia approvals answer ID approve` or `roomia approvals answer ID deny`."
    )?;
    Ok(())
}

/// One request as text, with what the app's card shows.
fn approval_card(
    room: &Path,
    request: &call_approval::Request,
    names: &Names,
    timeouts: &Approvals,
) -> String {
    let mut lines = vec![
        format!("Request {}", request.id),
        format!(
            "  Account: {}. Kind: {}",
            request.account,
            request.kind.name()
        ),
        format!("  Room: {}", room.display()),
        format!("  Asks: {}", request.question(names)),
        format!("  Detail: {}", request.detail),
    ];
    if let Some(reason) = &request.reason {
        lines.push(format!("  Reason: {reason}"));
    }
    if !request.task.is_empty() {
        lines.push(format!("  Task: {}", request.task));
    }
    lines.push(format!(
        "  Time left: {} s. With no answer the call is {}.",
        request.seconds_left(Utc::now()),
        unanswered(request, timeouts)
    ));
    lines
        .iter()
        .map(|line| plain_line(line) + "\n")
        .collect::<String>()
}

fn unanswered(request: &call_approval::Request, timeouts: &Approvals) -> &'static str {
    match timeouts.timeout(request.kind) {
        ApprovalTimeout::Allow => "approved automatically",
        ApprovalTimeout::Deny => "refused",
    }
}

/// The reason and the task are an agent's words: without control and text direction characters
/// they cannot redraw the terminal and show the user another request than the one answered.
fn plain_line(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect()
}

/// Shows request `id` and records the user's answer to it; approving asks first. An answer to a
/// request that is no longer waiting is an error that says what became of it.
fn answer_approval(
    rooms: &[PathBuf],
    id: &str,
    answer: call_approval::Answer,
    names: &Names,
    timeouts: &Approvals,
    input: &mut impl io::BufRead,
    out: &mut impl io::Write,
) -> Result<()> {
    use call_approval::{Answer, State};

    let mut found = None;
    for room in rooms {
        if let Some(request) = call_approval::read(room, id)? {
            found = Some((room, request));
            break;
        }
    }
    let (room, request) = found.with_context(|| {
        format!("no approval request {id}; `roomia approvals list` shows the waiting ones")
    })?;
    let check = |state: State| match state {
        State::Pending => Ok(()),
        State::Approved => Err(anyhow::anyhow!("request {id} was already approved")),
        State::Denied => Err(anyhow::anyhow!("request {id} was already denied")),
        State::Expired => Err(anyhow::anyhow!(
            "request {id} expired before this answer, which was not recorded; with no answer the \
             call is {}",
            unanswered(&request, timeouts)
        )),
    };
    check(request.state_at(Utc::now()))?;
    write!(out, "{}", approval_card(room, &request, names, timeouts))?;
    let wanted = match answer {
        Answer::Approve => {
            write!(out, "Approve this call? [y/N] ")?;
            out.flush()?;
            let mut line = String::new();
            input.read_line(&mut line)?;
            anyhow::ensure!(
                matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
                "not approved; the request still waits until its time runs out"
            );
            State::Approved
        }
        Answer::Deny => State::Denied,
    };
    // The state moves once under the folder lock, so the app or the deadline may have won.
    let state = call_approval::answer(room, id, answer, "cli")?;
    if state != wanted {
        check(state)?;
    }
    writeln!(
        out,
        "{} request {id}.",
        match answer {
            Answer::Approve => "Approved",
            Answer::Deny => "Denied",
        }
    )?;
    Ok(())
}

fn can_delegate() -> Result<()> {
    anyhow::ensure!(
        env::var_os("ROOMIA_ROLE").is_none() || env::var("ROOMIA_DELEGATE").as_deref() == Ok("1"),
        "the current role does not allow delegation"
    );
    Ok(())
}

/// `roomia pin AGENT [--remove]`: reserve an agent for this room (#178), or remove this room's
/// reservation. The pin is written on the agent's `routing.toml` entry and in the user-wide
/// registry every room reads.
fn pin_command(agent: String, remove: bool, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    if remove {
        let removed = roomia_core::pin::clear_pin(&room, &agent)?;
        println!(
            "Unreserved {agent} (this room held it since {}).",
            removed.pinned_at.to_rfc3339()
        );
    } else {
        roomia_core::pin::set_pin(&room, &agent)?;
        println!(
            "Reserved {agent} for this room. No other room can call it until the reservation is \
             removed with `roomia pin {agent} --remove`."
        );
    }
    Ok(())
}

fn agent_roles(room: &Room) -> Result<serde_json::Value> {
    let settings = Settings::load(room.path())?;
    let policy = RoomPolicy::load(room.path())?;
    let roles = roles::Policy::load(room)?;
    // #178: an agent another room reserved is never hidden; each entry says so, and the owner
    // room's entry is marked pinned.
    let pins = roomia_core::pin::Registry::read();
    let agents = core_instances::names(&settings)
        .map(|name| {
            let mut value = match settings.agent_roles(name, &roles) {
                Ok(rules) => serde_json::to_value(rules)?,
                Err(error) => serde_json::json!({"permission_error": error.to_string()}),
            };
            value["agent"] = name.into();
            value["adapter"] = settings.adapter(name).into();
            if let Some(label) = settings.label(name) {
                value["label"] = label.into();
            }
            if let Some(reservation) = pins.reserved_for(room, name) {
                value["reserved"] = reservation.reason.into();
                value["reserved_for"] = serde_json::json!(reservation.room);
                value["reserved_stale"] = reservation.stale.into();
            }
            // The registry is the cross-room authority; the room's own routing.toml marker is
            // the owner's record and keeps the mark visible if the registry was removed.
            if pins.pinned_for(room, name) || settings.pinned(name) {
                value["pinned"] = true.into();
            }
            if roles.trusted && settings.conversation(name) {
                value["conversation"] = serde_json::json!({
                    "round_trips": settings.conversation_round_trips(name),
                    "on_limit": settings.conversation_on_limit(name).as_str(),
                });
            }
            Ok(value)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(serde_json::json!({
        "agents": agents,
        "trusted": roles.trusted,
        "trust_notice": (!roles.trusted).then(|| trust::notice(room)),
        "ignored_settings": settings.ignored_settings(&policy, &roles),
        "senior_enabled": roles.senior,
        // [roles.NAME] tables from before #98: roles are fixed in code now.
        "obsolete_settings": roles.obsolete,
    }))
}

/// What a bare `roomia` prints in place of every command.
const START_HERE: &str = "\
Run AI agents in a shared room

Start here:
  roomia setup               answer the install questions
  roomia init                create a room in this project
  roomia lead ACCOUNT        open a leader session (claude, codex, ...)
  roomia call AGENT [TASK]   delegate a task to an agent
  roomia status              show the room

`roomia --help` lists every command.
";

fn parse_cli() -> Cli {
    let args: Vec<_> = env::args_os().collect();
    if args.len() == 1 {
        eprint!("{START_HERE}");
        std::process::exit(2);
    }
    let mut command = args.iter().skip(1);
    let first = loop {
        match command.next().and_then(|arg| arg.to_str()) {
            Some("--room") => {
                command.next();
            }
            Some(arg) if arg.starts_with("--room=") => {}
            first => break first,
        }
    };
    // The local --room on limits set and clear selects override mode.
    let mut parser = Cli::command();
    if first == Some("limits")
        && matches!(
            command.next().and_then(|arg| arg.to_str()),
            Some("set" | "clear")
        )
    {
        parser = parser.mut_arg("room", |arg| arg.global(false));
    }
    let mut matches = parser.get_matches_from(args);
    Cli::from_arg_matches_mut(&mut matches).unwrap_or_else(|error| error.exit())
}

fn main() -> Result<()> {
    let cli = parse_cli();
    let cwd = env::current_dir()?;
    let init = matches!(cli.command, Action::Init { .. });
    let job_room = matches!(
        cli.command,
        Action::Note { .. }
            | Action::Plugin {
                action: plugin::Action::Run { .. },
            }
    )
    .then(|| env::var_os("ROOMIA_JOB_ROOM").map(PathBuf::from))
    .flatten();
    let located = if init && cli.room.is_some() {
        cli.room.clone().unwrap_or_default()
    } else if init {
        // A project keeps its room in `.roomia`; an existing `./room` is still re-initialized.
        let legacy = PathBuf::from("./room");
        if legacy.join("sessions.json").is_file() {
            legacy
        } else {
            PathBuf::from("./.roomia")
        }
    } else {
        Room::locate(cli.room.as_deref().or(job_room.as_deref()), &cwd)
    };
    let room_path = located.as_path();
    let explicit_room = cli.room.is_some().then_some(room_path);
    let notify = !matches!(
        cli.command,
        Action::Mcp { .. }
            | Action::JobRun { .. }
            | Action::Status { .. }
            | Action::Pin { .. }
            | Action::Rooms { .. }
            | Action::Statusline { .. }
            | Action::Plugin { .. }
    );
    let result = run(cli.command, cwd, room_path, explicit_room);
    if notify {
        for notice in lesson_log::notices(room_path) {
            eprintln!("{notice}");
        }
    }
    result
}

fn run(
    command: Action,
    cwd: PathBuf,
    room_path: &Path,
    explicit_room: Option<&Path>,
) -> Result<()> {
    match command {
        Action::Status { json, all } => status_command(json, all, room_path)?,
        #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
        Action::Rooms {
            action: Some(RoomsAction::Rename { name }),
            ..
        } => rooms_rename(name, room_path)?,
        #[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
        Action::Rooms {
            action: Some(RoomsAction::RecoverRename { operation }),
            ..
        } => rooms_recover_rename(operation)?,
        Action::Rooms {
            action: Some(RoomsAction::Relink { workspace }),
            ..
        } => rooms_relink(workspace, room_path)?,
        Action::Rooms {
            action: Some(RoomsAction::Add { dir }),
            ..
        } => rooms_add(&dir)?,
        Action::Rooms {
            action: Some(RoomsAction::Delete { dir, parts }),
            ..
        } => rooms_delete(&dir, &parts)?,
        Action::Rooms {
            action: Some(RoomsAction::Hide { dir }),
            ..
        } => {
            user_command()?;
            app_parity::set_room_hidden(&dir, true)?;
        }
        Action::Rooms {
            action: Some(RoomsAction::Show { dir }),
            ..
        } => {
            user_command()?;
            app_parity::set_room_hidden(&dir, false)?;
        }
        Action::Rooms {
            action: Some(RoomsAction::Prune { confirm }),
            ..
        } => rooms_prune(confirm)?,
        Action::Rooms {
            action: None,
            json,
            all,
        } => rooms_list(json, all)?,
        Action::Handoff {
            command: HandoffAction::Gemini { task },
        } => handoff_gemini(task, room_path)?,
        Action::LeaderSwitch { action } => leader_switch_command(action, room_path)?,
        Action::Statusline {
            standalone,
            no_color,
        } => statusline_command(standalone, no_color, room_path, explicit_room)?,
        Action::Room { action } => room_setting_command(action, room_path)?,
        Action::Profile { action } => profile_command(action, &cwd, room_path)?,
        Action::Settings { action } => settings_command(action)?,
        Action::Theme { action } => theme_command(action)?,
        Action::Hardware { action } => hardware_command(action)?,
        Action::Setup {
            name,
            yes,
            ask,
            no_default,
        } => setup_command(name, yes, ask, no_default, &cwd)?,
        Action::Init {
            workspace,
            profile,
            temporary,
        } => init_command(workspace, temporary, profile, cwd, room_path)?,
        Action::Account { action } => account_command(action, room_path)?,
        Action::Lead {
            account,
            no_job_notifications,
            resume,
            fork,
            take_over,
            args,
        } => lead_command(
            account,
            no_job_notifications,
            resume,
            fork,
            take_over,
            args,
            room_path,
        )?,
        Action::Leader {
            action: LeaderAction::Stop { pid },
        } => {
            user_command()?;
            desktop::leader_stop(&Room::open(room_path)?, pid)?;
        }
        Action::Leader {
            action: LeaderAction::Switch { account },
        } => {
            user_command()?;
            app_parity::leader_switch(&Room::open(room_path)?, &account)?;
        }
        Action::Update {
            action: UpdateAction::Check,
        } => println!(
            "{}",
            desktop::update_report(&roomia_core::updates::Curl, &desktop::BUILD)?
        ),
        Action::Crash {
            action: CrashAction::List,
        } => println!("{}", desktop::crash_list()?),
        Action::Crash {
            action: CrashAction::Show { name },
        } => println!("{}", desktop::crash_show(name.as_deref())?),
        Action::Login { agent, yes } => login_command(agent, yes, room_path)?,
        Action::Agents {
            manual: Some(name),
            json,
        } => {
            let room = Room::open(room_path)?;
            refresh_model_list(&room, &name);
            let value = manual::read(&room, (!name.is_empty()).then_some(name.as_str()))?;
            if json || !io::stdout().is_terminal() {
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                println!("{}", manual_text(&value));
            }
        }
        Action::Lessons { action } => lessons_command(action, room_path)?,
        Action::Lesson { agent, lesson } => lesson_command(agent, lesson, room_path)?,
        Action::Agents { manual: None, json } => {
            let value = agent_roles(&Room::open(room_path)?)?;
            if json || !io::stdout().is_terminal() {
                println!("{}", serde_json::to_string_pretty(&value)?);
            } else {
                println!("{}", agents_text(&value));
            }
        }
        Action::Trust { path, list: false } => trust_command(path, explicit_room)?,
        Action::Trust { list: true, .. } => trust_list()?,
        Action::Untrust { path } => untrust_command(path, explicit_room)?,
        Action::Sandbox { action } => sandbox_cmd::run(action, room_path)?,
        Action::Doctor => preflight::doctor(room_path)?,
        Action::Approvals { action } => approvals_command(action, room_path, explicit_room)?,
        Action::Limits {
            action:
                Some(LimitsAction::Set {
                    account,
                    five_hour,
                    weekly,
                    five_hour_ask,
                    weekly_ask,
                    room,
                    until,
                }),
        } => limits_set(
            account,
            five_hour,
            weekly,
            five_hour_ask,
            weekly_ask,
            room,
            until,
            room_path,
        )?,
        Action::Limits {
            action: Some(LimitsAction::Clear { account, room }),
        } => limits_clear(account, room, room_path)?,
        Action::Limits { action: None } => limits_show(room_path, explicit_room)?,
        Action::Pin { agent, remove } => pin_command(agent, remove, room_path)?,
        Action::Call {
            agent,
            task,
            brief,
            model,
            category,
            level,
            menu_page,
            model_reason,
            role_reason,
            caps_reason,
            allow_unknown_model,
            role,
            effort,
            preset,
            max_context,
            fresh,
            estimate,
            override_quota_prediction,
            read_only,
            worktree,
            no_report,
            timeout,
            paths,
            edit,
            moved,
            read,
            expected_shell,
            shell_free,
            background,
            continuation,
            conversation,
            conversation_reason,
            from_saved,
            worker,
            session_hours,
            plan,
            reason,
            dry_run,
        } => call_command(
            agent,
            (task.unwrap_or_default(), brief.into()),
            model,
            menu::Ask {
                category,
                level,
                page: menu_page,
                ..Default::default()
            },
            model_reason,
            role_reason,
            caps_reason,
            allow_unknown_model,
            role,
            effort,
            preset,
            (max_context, fresh),
            estimate,
            override_quota_prediction,
            read_only,
            worktree,
            no_report,
            timeout,
            paths,
            (edit, moved, read),
            (expected_shell, shell_free),
            background,
            continuation,
            conversation,
            conversation_reason,
            from_saved,
            worker,
            session_hours,
            plan,
            reason,
            dry_run,
            room_path,
        )?,
        Action::Estimates { action: None } => estimates_table(room_path)?,
        Action::Estimates {
            action: Some(EstimatesAction::Backtest),
        } => estimates_backtest(room_path)?,
        Action::Cost { since, by } => cost_command(since, by, room_path)?,
        Action::Jobs { json, history, .. } if history.history => {
            jobs_history::run(&history, json, room_path)?
        }
        Action::Jobs {
            json,
            wait_finish,
            provisional,
            timeout,
            ..
        } => jobs_command(json, wait_finish, provisional, timeout, room_path)?,
        Action::Blame { file } => blame_cmd::run(&file, room_path)?,
        Action::Job { id, all: true, .. } => cancel_all_jobs(&id, room_path)?,
        Action::Job {
            id,
            target,
            more,
            timeout,
            until,
            recover,
            json,
            ..
        } => job_command(
            id,
            target,
            more,
            timeout,
            until,
            (recover, json),
            room_path,
        )?,
        Action::JobRun { id } => calls::run_job(&Room::open(room_path)?, &id)?,
        Action::Tests {
            action: TestsAction::Detect { write },
        } => print!(
            "{}",
            roomia_core::test_runner::detect_config(&Room::open(room_path)?, write)?
        ),
        Action::Languages { action } => languages_command(action, room_path)?,
        Action::Plugin { action } => plugin::run(action, room_path),
        Action::Check { dir, base } => check_command(dir, base, room_path)?,
        Action::Inbox { clear } => inbox_command(clear, room_path)?,
        Action::Worktrees {
            action: Some(WorktreesAction::Remove { id, yes }),
            ..
        } => calls::remove_worktree(&Room::open(room_path)?, &id, yes)?,
        Action::Worktrees {
            clean,
            action: None,
        } => calls::worktrees(&Room::open(room_path)?, clean)?,
        Action::Merge {
            action: MergeAction::Review { id },
        } => {
            use std::io::Write;

            human_command()?;
            let room = Room::open(room_path)?;
            let review = Jobs::new(&room).show_diff(&room, &id)?;
            let mut out = io::stdout().lock();
            writeln!(
                out,
                "Commit {}\n",
                review["commit"].as_str().unwrap_or_default()
            )?;
            writeln!(out, "{}", review["diff"].as_str().unwrap_or_default())?;
            let jobs = Jobs::new(&room);
            let selector = format!("id {}", review["id"].as_str().unwrap_or_default());
            let (units, choice) = if review["waiting"] == true {
                let commit = review["commit"].as_str().unwrap_or_default();
                (
                    jobs.review_units(&room, &selector, commit),
                    "`merge approve --drop N,N` can leave out",
                )
            } else {
                (
                    jobs.landed_units(&room, &selector),
                    "`merge revert --only N,N` can take back",
                )
            };
            match units {
                Ok(units) if !units.is_empty() => {
                    writeln!(out, "Changes {choice}:")?;
                    for unit in units {
                        writeln!(out, "  {}  {}", unit.id, unit.label())?;
                    }
                    writeln!(out)?;
                }
                Ok(_) => {}
                Err(error) => writeln!(out, "Changes cannot be listed: {error:#}\n")?,
            }
            let auto = &review["auto_review"];
            if let Some(cleared) = auto["cleared"].as_bool() {
                writeln!(
                    out,
                    "Automatic reviewer ({}): {}: {}",
                    auto["reviewer"].as_str().unwrap_or("not called"),
                    if cleared {
                        "no problem found"
                    } else {
                        "escalated"
                    },
                    auto["reason"].as_str().unwrap_or_default()
                )?;
            }
            let kind = if review["waiting"] == true {
                "Approval"
            } else {
                "Review"
            };
            writeln!(
                out,
                "{kind} receipt {}",
                review["receipt"].as_str().unwrap_or_default()
            )?;
            out.flush()?;
        }
        Action::Merge {
            action: MergeAction::MarkReviewed { id, receipt },
        } => {
            human_command()?;
            let room = Room::open(room_path)?;
            println!(
                "{}",
                Jobs::new(&room).mark_reviewed(&room, &id, reviewer(), &receipt)?
            );
        }
        Action::Merge {
            action:
                MergeAction::Approve {
                    id,
                    receipt,
                    reason,
                    dropped,
                },
        } => {
            human_command()?;
            let room = Room::open(room_path)?;
            println!(
                "{}",
                calls::approve_review(&room, reviewer(), &id, &receipt, &reason, &dropped)?
            );
        }
        Action::Merge {
            action: MergeAction::SendBack { id, note, line },
        } => {
            human_command()?;
            let room = Room::open(room_path)?;
            let note =
                calls::send_back_note(&room, &id, note.as_deref().unwrap_or_default(), &line)?;
            println!("{}", calls::send_back_review(&room, &id, &note)?);
        }
        Action::Merge {
            action: MergeAction::Reject { id, reason },
        } => {
            human_command()?;
            let room = Room::open(room_path)?;
            println!(
                "{}",
                Jobs::new(&room).reject_review_by(&room, reviewer(), &id, &reason)?
            );
        }
        Action::Merge {
            action: MergeAction::AskLeader { id, reason },
        } => {
            user_command()?;
            let room = Room::open(room_path)?;
            println!(
                "{}",
                Jobs::new(&room).ask_leader_review(&room, &id, &reason)?
            );
        }
        Action::Merge {
            action: MergeAction::NextStep { id, step },
        } => {
            user_command()?;
            let room = Room::open(room_path)?;
            println!("{}", Jobs::new(&room).choose_next_step(&room, &id, step)?);
        }
        Action::Merge {
            action: MergeAction::Revert { id, only },
        } => {
            human_command()?;
            println!(
                "{}",
                calls::revert_job(&Room::open(room_path)?, reviewer(), &id, only.as_deref())?
            );
        }
        Action::Merge {
            action: MergeAction::Retry { id },
        } => println!("{}", calls::retry_merge(&Room::open(room_path)?, &id)?),
        Action::Merge {
            action: MergeAction::Close { id, reason },
        } => {
            human_command()?;
            println!(
                "{}",
                calls::close_merge(&Room::open(room_path)?, &id, &reason)?
            );
        }
        Action::Merge {
            action: MergeAction::Ack { id, note, job },
        } => {
            human_command()?;
            println!(
                "{}",
                calls::acknowledge_outside(&Room::open(room_path)?, &id, &note, job.as_deref())?
            );
        }
        Action::Merge {
            action: MergeAction::Salvage { id },
        } => println!("{}", calls::salvage(&Room::open(room_path)?, &id)?),
        Action::Route {
            task,
            tier,
            kind,
            session_hours,
        } => route_command(task, tier, kind, session_hours, room_path)?,
        Action::Plan { action } => plan_command(action, room_path)?,
        Action::Vault { action } => vault_command(action, &cwd, room_path)?,
        Action::Note { action } => note_command(action, &cwd, room_path)?,
        Action::Session {
            action:
                SessionAction::Note {
                    asked,
                    done,
                    went_wrong,
                    learned,
                    decisions,
                    left,
                },
        } => session_note(asked, done, went_wrong, learned, decisions, left, room_path)?,
        Action::Worker {
            action: Some(WorkerAction::Login { account }),
            ..
        } => {
            human_command()?;
            account::worker_login(&account)?;
        }
        Action::Worker {
            action: Some(WorkerAction::Logins),
            ..
        } => account::worker_logins()?,
        Action::Worker {
            action: Some(WorkerAction::Reset { name }),
            ..
        } => {
            human_command()?;
            account::worker_reset(&name)?;
        }
        Action::Worker {
            action: None,
            once,
            max_hours,
        } => worker_command(once, max_hours, room_path)?,
        Action::Backlog {
            command:
                BacklogAction::Add {
                    task,
                    agent,
                    verify,
                    repeat,
                    edit,
                    moved,
                    read,
                },
        } => backlog_add(task, agent, verify, repeat, (edit, moved, read), room_path)?,
        Action::Backlog {
            command:
                BacklogAction::AddDoc {
                    modules,
                    missing,
                    limit,
                },
        } => backlog_add_doc(modules, missing, limit, room_path)?,
        Action::Backlog {
            command: BacklogAction::List,
        } => backlog_list(room_path)?,
        Action::Local {
            command: LocalAction::Busy,
        } => local_busy(room_path)?,
        Action::Mail { command } => mail_command(command, room_path)?,
        Action::Backlog {
            command: BacklogAction::Approve { file },
        } => backlog_approve(file, room_path)?,
        Action::Quota {
            agent,
            refresh,
            force,
            clear_provider,
        } => quota_command(agent, refresh, force, clear_provider, room_path)?,
        Action::Scores(args) => scores_cmd::run(&args, room_path)?,
        Action::Briefing { leader } => briefing_command(leader, room_path)?,
        Action::Open { agent, run } => open_command_run(agent, run, room_path)?,
        Action::Mcp {
            channel,
            print_instructions,
        } => mcp_command(channel, print_instructions, room_path)?,
    }
    Ok(())
}

fn status_command(json: bool, all: bool, room_path: &Path) -> Result<()> {
    anyhow::ensure!(
        room_path.join("sessions.json").is_file(),
        "there is no room here: run `roomia init` to create one"
    );
    let room = Room::open(room_path)?;
    let view = RoomView::build(
        &room,
        &ViewOptions {
            mode: ViewMode::ReadOnly,
            now: Utc::now(),
            progress_bytes: if json { 65_536 } else { 0 },
        },
    )?;
    if json {
        // The same discovery as `rooms prune` and the app: moved rooms show where they are.
        let rooms = RoomsIndex::read_located(all, &RoomPaths::read())?;
        let mut room_json = serde_json::json!(view);
        // #178: the pins this room sees, so another room's reservation is in the JSON too.
        room_json["reservations"] = serde_json::json!(
            roomia_core::pin::reservations(&room)
                .into_iter()
                .map(|(agent, reservation)| serde_json::json!({
                    "agent": agent,
                    "reserved": reservation.reason,
                    "room": reservation.room,
                    "stale": reservation.stale,
                }))
                .collect::<Vec<_>>()
        );
        room_json["mail"] = serde_json::json!(roomia_core::leader_mail::watermark(room.path())?);
        if all
            && let Ok(queue) = &view.merge_queue
            && !queue.acknowledged_outside.is_empty()
        {
            // `status --all` keeps the acknowledged landings (each carries `acknowledged`).
            let mut list = room_json["merge_queue"]["landed_outside"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            list.extend(
                queue
                    .acknowledged_outside
                    .iter()
                    .map(|entry| serde_json::json!(entry)),
            );
            room_json["merge_queue"]["landed_outside"] = list.into();
        }
        println!(
            "{}",
            serde_json::json!({ "room": room_json, "rooms": rooms })
        );
    } else {
        println!(
            "{} ({}/{} chairs busy)",
            view.project, view.chairs.busy, view.chairs.total
        );
        if let Some(usage) = view.leader_usage {
            println!("{}", usage.session_summary());
            println!(
                "Leader tokens, sessions active today (UTC): {}",
                usage.today.summary()
            );
            println!(
                "Leader tokens, sessions active in 7 days: {}",
                usage.week.summary()
            );
        }
        for (agent, reservation) in roomia_core::pin::reservations(&room) {
            println!("{agent}: {}", reservation.reason);
        }
        for agent in roomia_core::pin::pinned_agents(&room) {
            println!("{agent}: reserved for this room.");
        }
        if let Ok(queue) = &view.merge_queue
            && queue.job_records > 0
        {
            let share = queue
                .landed_outside_share
                .map_or("n/a".to_owned(), |share| format!("{share:.1}%"));
            println!(
                "Landed outside the queue: {} of {} job records ({share})",
                queue.landed_outside_count, queue.job_records
            );
        }
        for (id, reason) in view.outside_plan_reasons {
            println!("Job {id} is outside a plan. {reason}");
        }
    }
    Ok(())
}

#[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
fn rooms_rename(name: String, room_path: &Path) -> Result<()> {
    human_command()?;
    rename_room(&Room::open(room_path)?, &name)?;
    Ok(())
}

#[cfg(any(target_os = "macos", all(target_os = "linux", target_env = "gnu")))]
fn rooms_recover_rename(operation: String) -> Result<()> {
    human_command()?;
    let outcome = roomia_core::room_locator::recover_rename_with(
        &operation,
        Some(&providers::claude_code::job_channel::ClaudeChannelRename),
    )?;
    println!(
        "Recovered workspace rename to {}",
        outcome.workspace.display()
    );
    println!(
        "Retained worktree records repaired: {}",
        outcome.repaired_worktrees
    );
    // The interrupted process may have died before moving the saved leader sessions.
    let room = [".roomia", "room"]
        .into_iter()
        .map(|name| outcome.workspace.join(name))
        .chain([outcome.workspace.clone()])
        .find_map(|path| Room::open(path).ok());
    if let Some(room) = room {
        println!(
            "Saved leader sessions moved: {}",
            repair_leader_history(&room)?
        );
    }
    Ok(())
}

fn rooms_relink(workspace: Option<PathBuf>, room_path: &Path) -> Result<()> {
    human_command()?;
    relink_room(&Room::open(room_path)?, workspace.as_deref())?;
    Ok(())
}

/// The room in `dir`, `dir/room` or `dir/.roomia`: the first holding a `sessions.json`, as the
/// app's Open room finds it.
fn room_in(dir: &Path) -> Result<Room> {
    let dir = roomia_platform::fs::canonicalize(dir)
        .with_context(|| format!("could not open folder {}", dir.display()))?;
    let found = [dir.clone(), dir.join("room"), dir.join(".roomia")]
        .into_iter()
        .find(|candidate| candidate.join("sessions.json").is_file())
        .with_context(|| format!("no room in {}", dir.display()))?;
    Room::open(found)
}

/// `roomia rooms add DIR`: the app's Open room.
fn rooms_add(dir: &Path) -> Result<()> {
    human_command()?;
    let room = room_in(dir)?;
    roomia_core::registry::register_room(room.path(), Utc::now())?;
    println!("Added {} to the rooms list", room.path().display());
    Ok(())
}

/// `roomia rooms delete DIR`: the app's Delete dialog, one flag per checkbox, refused for the
/// same reasons. --forget-only removes the list entry at once. The other parts are all checked
/// first, and removed only with --yes. The path checks are core's `room_data`.
fn rooms_delete(dir: &Path, parts: &DeleteArgs) -> Result<()> {
    human_command()?;
    // The app's order: data first and the list entry last, so a failure leaves the room listed.
    let chosen: Vec<RoomPart> = [
        (parts.sessions, RoomPart::Sessions),
        (parts.jobs, RoomPart::Jobs),
        (parts.vault, RoomPart::Vault),
        (parts.settings, RoomPart::Settings),
        (parts.list_entry, RoomPart::ListEntry),
    ]
    .into_iter()
    .filter_map(|(picked, part)| picked.then_some(part))
    .collect();
    anyhow::ensure!(
        parts.forget_only || !chosen.is_empty(),
        "nothing chosen: pass --forget-only to only remove the room from the list, or name each \
         part to remove with --list-entry, --settings, --sessions, --jobs or --vault"
    );
    let room = room_in(dir)?;
    ensure_room_idle(&room)?;
    ensure_room_not_moved(&room)?;
    let path = room.path().display();
    if parts.forget_only {
        if roomia_core::registry::forget_room(&room)? {
            println!("Removed {path} from the rooms list; its folder and data stay");
        } else {
            println!("{path} was not in the rooms list");
        }
        return Ok(());
    }
    let project = room_data::project_of(&room).map_err(anyhow::Error::msg)?;
    // Every chosen part passes its checks before any is removed.
    let mut planned = Vec::new();
    for part in &chosen {
        planned.extend(part.plan(&room, &project)?);
    }
    if !parts.yes {
        println!("Would remove from the room {path}:");
        for line in planned {
            println!("  {line}");
        }
        println!("Nothing was changed. Run again with --yes to remove it.");
        return Ok(());
    }
    for part in chosen {
        println!("{}", part.remove(&room, &project)?);
    }
    Ok(())
}

/// One part of a room that `roomia rooms delete` can remove.
#[derive(Clone, Copy)]
enum RoomPart {
    Sessions,
    Jobs,
    Vault,
    Settings,
    ListEntry,
}

impl RoomPart {
    fn flag(self) -> &'static str {
        match self {
            Self::Sessions => "--sessions",
            Self::Jobs => "--jobs",
            Self::Vault => "--vault",
            Self::Settings => "--settings",
            Self::ListEntry => "--list-entry",
        }
    }

    /// What removing this part takes away, one line each, after its checks. Changes nothing in
    /// the room or the project.
    fn plan(self, room: &Room, project: &Path) -> Result<Vec<String>> {
        use roomia_core::leaders;

        let flag = self.flag();
        let lines = match self {
            Self::Sessions => {
                let id = room.id()?.map(|id| id.to_string());
                let saved = leaders::sessions_for_located(
                    &leaders::directory()?,
                    room.path(),
                    id.as_deref(),
                    &RoomPaths::read(),
                );
                let line = format!("saved leader sessions ({}) and history", saved.len());
                vec![line]
            }
            Self::Jobs => entry_lines(room_data::jobs_targets(room, project))?,
            Self::Vault => entry_lines(room_data::vault_targets(room, project))?,
            Self::Settings => {
                let mut lines = entry_lines(room_data::settings_targets(room, project))?;
                for line in &mut lines {
                    if line.ends_with("room.toml") {
                        line.push_str(" (all but where the project is)");
                    }
                }
                if trust::entries()?.contains(project) {
                    lines.push(format!("the trust record of {}", project.display()));
                }
                lines
            }
            Self::ListEntry => vec!["the room's entry in the rooms list".to_owned()],
        };
        if lines.is_empty() {
            return Ok(vec![format!("{flag}: nothing to remove")]);
        }
        Ok(lines
            .into_iter()
            .map(|line| format!("{flag}: {line}"))
            .collect())
    }

    /// Removes this part and says what went.
    fn remove(self, room: &Room, project: &Path) -> Result<String> {
        use roomia_core::leaders;

        Ok(match self {
            Self::Sessions => {
                let dir = leaders::directory()?;
                let removed = leaders::forget_history_located(&dir, room, &RoomPaths::read())?;
                format!("{removed} saved leader session(s) removed")
            }
            Self::Jobs => {
                let removed = room_data::remove_jobs(room, project).map_err(anyhow::Error::msg)?;
                format!("Job records removed; {removed} kept checkout(s) removed")
            }
            Self::Vault => {
                room_data::remove_vault(room, project).map_err(anyhow::Error::msg)?;
                "Vault notes, memory graph, minutes and deliverables removed".to_owned()
            }
            Self::Settings => {
                room_data::reset_settings(room, project).map_err(anyhow::Error::msg)?;
                "Settings reset; trust record and usage history removed".to_owned()
            }
            Self::ListEntry => {
                if roomia_core::registry::forget_room(room)? {
                    "Removed from the rooms list".to_owned()
                } else {
                    "It was not in the rooms list".to_owned()
                }
            }
        })
    }
}

/// The paths a `room_data` check found, for printing. A link says that only it goes.
fn entry_lines(targets: Result<Vec<PathBuf>, String>) -> Result<Vec<String>> {
    Ok(targets
        .map_err(anyhow::Error::msg)?
        .into_iter()
        .map(|target| {
            if target.is_symlink() {
                format!("{} (a link; what it points to stays)", target.display())
            } else {
                target.display().to_string()
            }
        })
        .collect())
}

/// Refuses while a leader of the room runs, or one of its jobs runs, waits or is queued.
fn ensure_room_idle(room: &Room) -> Result<()> {
    use roomia_core::leaders;

    let id = room.id()?.map(|id| id.to_string());
    let blocking = leaders::blocking_for(
        &leaders::directory()?,
        room.path(),
        id.as_deref(),
        &RoomPaths::read(),
    );
    if !blocking.is_empty() {
        let list: Vec<String> = blocking
            .iter()
            .map(|leader| format!("PID {} ({})", leader.pid, leader.program))
            .collect();
        anyhow::bail!(
            "a leader of this room runs: {}; end it first",
            list.join(", ")
        );
    }
    if room.path().join("jobs").is_dir() {
        let pending = roomia_core::view::job_history(room, Utc::now())?
            .iter()
            .filter(|job| job.status.pending())
            .count();
        anyhow::ensure!(
            pending == 0,
            "{pending} job(s) of this room run, wait or are queued; let them finish or cancel them first"
        );
    }
    Ok(())
}

/// Refuses a room whose project folder is gone, or that moved since it was recorded.
fn ensure_room_not_moved(room: &Room) -> Result<()> {
    use roomia_core::room_locator;

    let workspace = room.workspace();
    let workspace = roomia_platform::fs::canonicalize(&workspace)
        .with_context(|| format!("could not resolve project folder {}", workspace.display()))?;
    if let Some(id) = room.id()? {
        let location = room_locator::locate(
            &id,
            room_locator::Candidates {
                room: Some(room.path()),
                workspace: Some(&workspace),
            },
        )?;
        anyhow::ensure!(
            !location.moved(),
            "the room or project moved; run `roomia rooms relink` first"
        );
    }
    Ok(())
}

/// `roomia rooms`: one line per room of the index — name, chairs busy of total, the
/// five-hour token spend and the agents seated, if any.
fn rooms_list(json: bool, all: bool) -> Result<()> {
    // The same discovery as `status --json` and the app: moved rooms show where they are.
    let index = RoomsIndex::read_located(all, &RoomPaths::read())?;
    if json {
        println!("{}", serde_json::to_string(&index)?);
        return Ok(());
    }
    for entry in &index.rooms {
        let total = if entry.exists {
            Room::open(&entry.room)
                .ok()
                .and_then(|room| RoomPolicy::load(room.path()).ok())
                .map(|policy| policy.chairs)
        } else {
            None
        };
        let chairs = format!(
            "{}/{} chairs",
            entry.chairs_busy,
            total.map_or_else(|| "?".to_owned(), |total| total.to_string())
        );
        let agents = if entry.agents.is_empty() {
            String::new()
        } else {
            format!("  {}", entry.agents.join(", "))
        };
        println!(
            "{}  {chairs}  {} tok{agents}",
            room_name(entry),
            entry.spend_short()
        );
    }
    Ok(())
}

/// The room's name for the listing: its project, or the folder around a bare `.roomia`/`room`
/// directory (which `project_name` would report as `.roomia` or `room`).
fn room_name(entry: &RoomEntry) -> String {
    if let Some(project) = &entry.project
        && !matches!(project.as_str(), ".roomia" | "room")
    {
        return project.clone();
    }
    let folder = match entry.room.file_name().and_then(|name| name.to_str()) {
        Some(".roomia" | "room") => entry.room.parent().unwrap_or(&entry.room),
        _ => &entry.room,
    };
    folder
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| entry.room.display().to_string())
}

fn rooms_prune(confirm: bool) -> Result<()> {
    if confirm {
        human_command()?;
    }
    let pruned = roomia_core::registry::prune_missing(confirm)?;
    if pruned.missing.is_empty() {
        println!("No registry entries with missing room folders.");
    }
    for room in &pruned.missing {
        let action = if confirm {
            "Removed registry entry for"
        } else {
            "Would remove registry entry for"
        };
        println!("{action} {}", room.display());
    }
    for (recorded, current) in &pruned.moved {
        println!(
            "Kept {}: the room is now at {}",
            recorded.display(),
            current.display()
        );
    }
    for room in &pruned.pending {
        println!(
            "Kept {}: an interrupted rename fences it; `roomia status` in the room names the operation to recover",
            room.display()
        );
    }
    if !confirm && !pruned.missing.is_empty() {
        println!("Run `roomia rooms prune --confirm` to remove these entries.");
    }
    Ok(())
}

fn handoff_gemini(task: String, room_path: &Path) -> Result<()> {
    can_delegate()?;
    println!("{}", handoff::gemini(&Room::open(room_path)?, &task)?);
    Ok(())
}

fn leader_switch_command(action: LeaderSwitchAction, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    match action {
        LeaderSwitchAction::Request { account } => {
            human_command()?;
            println!("{}", leader_switch::request(&room, &account)?);
        }
        LeaderSwitchAction::Status => {
            let status = leader_switch::pending(&room).map(|request| {
                serde_json::json!({
                    "id": request.id,
                    "to": request.to,
                    "requested_at": request.requested_at,
                    "ready": leader_switch::ready(&room, &request.id),
                })
            });
            println!("{}", serde_json::to_string(&status)?);
        }
        LeaderSwitchAction::Cancel => {
            human_command()?;
            leader_switch::cancel(&room)?;
        }
    }
    Ok(())
}

fn statusline_command(
    standalone: bool,
    no_color: bool,
    room_path: &Path,
    explicit_room: Option<&Path>,
) -> Result<()> {
    if standalone {
        statusline::standalone(Room::open(room_path)?.path(), no_color)?;
    } else {
        providers::claude_code::statusline::run(explicit_room, no_color);
    }
    Ok(())
}

fn setup_command(
    name: Option<String>,
    yes: bool,
    ask: bool,
    no_default: bool,
    cwd: &Path,
) -> Result<()> {
    human_command()?;
    let interactive = ask || (!yes && io::stdin().is_terminal());
    let options = profiles::SetupOptions {
        name,
        make_default: if no_default {
            Some(false)
        } else if interactive {
            None
        } else {
            Some(true)
        },
    };
    profiles::setup(
        &options,
        &mut io::stdin().lock(),
        &mut io::stdout(),
        interactive,
        cwd,
    )?;
    Ok(())
}

fn init_command(
    workspace: Option<PathBuf>,
    temporary: bool,
    profile: Option<String>,
    cwd: PathBuf,
    room_path: &Path,
) -> Result<()> {
    human_command()?;
    let existing = room_path.join("sessions.json").try_exists()?;
    let configured = existing
        || room_path.join("room.toml").try_exists()?
        || room_path.join("routing.toml").try_exists()?;
    // A new `.roomia` room works on the project folder that holds it, not on itself.
    let workspace = workspace.or_else(|| {
        (room_path.file_name().is_some_and(|name| name == ".roomia")
            && !room_path.join("room.toml").try_exists().unwrap_or(true))
        .then(|| room_path.parent().map(Path::to_owned))
        .flatten()
        .map(|dir| {
            if dir.as_os_str().is_empty() {
                cwd.clone()
            } else {
                dir
            }
        })
    });
    // roomia never runs `git init`; stop before any room file is written.
    roomia_core::workspace::require_git_repository(
        &cwd.join(workspace.as_deref().unwrap_or(room_path)),
    )?;
    let room = if configured {
        // An existing room keeps its files; only missing ones are added, as before.
        if let Some(name) = &profile {
            anyhow::bail!(
                "{} already holds a room configuration; `roomia init {name}` only \
                 creates a new room",
                room_path.display()
            );
        }
        Room::init_with_workspace(room_path, workspace.as_deref())?
    } else {
        let first_run = profile.is_none()
            && env::var_os("ROOMIA_ROLE").is_none()
            && io::stdin().is_terminal()
            && roomia_core::profile::setup::first_run()?;
        let name = if first_run {
            // The first room on this machine: answer the install questions first.
            profiles::setup(
                &profiles::SetupOptions {
                    name: None,
                    make_default: None,
                },
                &mut io::stdin().lock(),
                &mut io::stdout(),
                true,
                &cwd,
            )?
        } else {
            profile.map_or_else(roomia_core::profile::default_name, Ok)?
        };
        let path = cwd.join(room_path);
        let agents_from = workspace.as_ref().map_or(&path, |dir| dir);
        let rendered = profiles::render_for_init(&name, &path, &cwd.join(agents_from))?;
        let room = Room::init_from_profile(room_path, workspace.as_deref(), &rendered)?;
        println!(
            "created a room at {} with profile {name}",
            room.path().display()
        );
        room
    };
    // The vault needs git; a room without it still works, so a failure is only reported.
    if let Err(error) = roomia_core::vault::Vault::init(room.path(), &room.workspace()) {
        eprintln!("could not create the room vault: {error:#}; run `roomia vault init` later");
    }
    if temporary {
        roomia_core::registry::mark_temporary(&room)?;
    }
    let _ = roomia_core::registry::register_room(room.path(), Utc::now());
    if !trust::is_trusted(&room)? {
        if !existing && env::var_os("ROOMIA_ROLE").is_none() && io::stdin().is_terminal() {
            use io::Write;
            eprint!("{} [y/N] ", trust::question(&room.workspace()));
            io::stderr().flush()?;
            let mut answer = String::new();
            io::stdin().read_line(&mut answer)?;
            if matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
                trust::set(&room.workspace(), true)?;
            }
        }
        if !trust::is_trusted(&room)? {
            eprintln!("{}", cli_trust_notice(&room));
        }
    }
    Ok(())
}

/// The untrusted notice, worded to whoever reads it: the user in their own terminal, else the
/// agent that has to ask them.
fn cli_trust_notice(room: &Room) -> String {
    if reviewer() == Reviewer::User {
        trust::user_notice(room)
    } else {
        trust::notice(room)
    }
}

fn account_command(action: AccountAction, room_path: &Path) -> Result<()> {
    human_command()?;
    match action {
        AccountAction::Add {
            service,
            name,
            label,
            method,
            yes,
            no_login,
        } => {
            let room = room_path
                .join("sessions.json")
                .is_file()
                .then(|| Room::open(room_path))
                .transpose()?;
            let name = account::add(
                &service,
                name.as_deref(),
                method.as_deref(),
                yes,
                no_login,
                room.as_ref().map(|room| (room, label.as_deref())),
            )?;
            println!(
                "done. Use it with: roomia call {name} \"task\" --read . --plan none --reason \"standalone: Standalone task\""
            );
        }
        AccountAction::List { json } => account::list(json)?,
        AccountAction::Login { name } => account::login(&name)?,
        AccountAction::Remove { name } => {
            let registered =
                account::find(&name)?.with_context(|| format!("no account named {name}"))?;
            // `name` may be the name the user chose; the room and the registry use the id.
            let id = registered.name.as_str();
            if room_path.join("sessions.json").is_file() {
                let room = Room::open(room_path)?;
                if unlink_instance(&room, id)? {
                    println!("unlinked {name} from this room");
                } else if !registered.scoped {
                    account::remove(id)?;
                } else {
                    anyhow::bail!("account {name} is not linked to this room");
                }
            } else if registered.scoped {
                anyhow::bail!("open the room to remove its link to {name}");
            } else {
                account::remove(id)?;
            }
        }
        AccountAction::Link {
            name,
            service,
            dir,
            yes,
        } => {
            if let (Some(service), Some(dir)) = (&service, dir) {
                account::link(&name, service, &dir, yes)?;
                if room_path.join("sessions.json").is_file() {
                    link_account(&Room::open(room_path)?, &name, None)?;
                    account::scope(&name)?;
                }
            } else {
                link_account(&Room::open(room_path)?, &name, None)?;
            }
        }
        AccountAction::Alias { name, dir, remove } => {
            account::alias(&name, &dir, remove)?;
        }
        AccountAction::Order { names } => {
            account::order(&names)?;
            account::list(false)?;
        }
        AccountAction::Rename { name, new } => account::rename(&name, &new)?,
    }
    Ok(())
}

fn lead_command(
    account: String,
    no_job_notifications: bool,
    resume: Option<String>,
    fork: bool,
    take_over: bool,
    args: Vec<String>,
    room_path: &Path,
) -> Result<()> {
    if take_over {
        user_command()?;
    }
    user_terminal()?;
    // Absolute: a take-over starts the leader in the other leader's folder.
    let room = Room::open(
        roomia_core::platform::os::fs::canonicalize(room_path)
            .unwrap_or_else(|_| room_path.to_owned()),
    )?;
    profiles::ensure_room_valid(&room)?;
    let resume = if take_over {
        Some(desktop::take_over(&room, &account, &args)?)
    } else {
        resume.map(|session| lead::Resume {
            session: Some(session).filter(|session| !session.is_empty()),
            fork,
        })
    };
    lead::run(
        &room,
        &account,
        &args,
        no_job_notifications,
        resume.as_ref(),
    )?;
    Ok(())
}

fn login_command(agent: String, yes: bool, room_path: &Path) -> Result<()> {
    human_command()?;
    if account::find(&agent)?.is_some() {
        account::login(&agent)?;
    } else {
        let room = Room::open(room_path)?;
        let instance =
            core_instances::Instance::resolve(&room, &Settings::load(room.path())?, &agent)?;
        InstanceLogin::login(&instance, yes)?;
    }
    Ok(())
}

fn lessons_command(action: LessonAction, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    match action {
        LessonAction::Add { agent, text, job } => {
            let result = lesson_log::add(&room, &agent, &text, job.as_deref())?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        LessonAction::Review { agent } => {
            print!("{}", lesson_log::review(&room, &agent)?.display());
        }
        LessonAction::Promote { agent, text, user } => {
            let result = lesson_log::promote(&room, &agent, &text, user)?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
    }
    Ok(())
}

fn lesson_command(agent: String, lesson: String, room_path: &Path) -> Result<()> {
    let result = lesson_log::add(&Room::open(room_path)?, &agent, &lesson, None)?;
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}

fn trust_command(path: Option<PathBuf>, explicit_room: Option<&Path>) -> Result<()> {
    human_command()?;
    println!(
        "trusted {}",
        trust::set(&trust_path(path, explicit_room)?, true)?.display()
    );
    Ok(())
}

fn trust_list() -> Result<()> {
    for path in trust::entries()? {
        println!("{}", path.display());
    }
    Ok(())
}

fn untrust_command(path: Option<PathBuf>, explicit_room: Option<&Path>) -> Result<()> {
    human_command()?;
    println!(
        "untrusted {}",
        trust::set(&trust_path(path, explicit_room)?, false)?.display()
    );
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn limits_set(
    account: String,
    five_hour: u8,
    weekly: u8,
    five_hour_ask: Option<u8>,
    weekly_ask: Option<u8>,
    room: bool,
    until: Option<String>,
    room_path: &Path,
) -> Result<()> {
    user_terminal()?;
    if five_hour_ask.is_some() || weekly_ask.is_some() {
        set_with_asks(&account, (five_hour_ask, five_hour), (weekly_ask, weekly))?;
    } else {
        let scope = room.then(|| Room::open(room_path)).transpose()?;
        Budgets::set(
            &account,
            five_hour,
            weekly,
            scope.as_ref().map(|room| (room.path(), until.as_deref())),
        )?;
    }
    Ok(())
}

fn limits_clear(account: String, room: bool, room_path: &Path) -> Result<()> {
    user_terminal()?;
    if room {
        Budgets::clear_room(Room::open(room_path)?.path(), &account)?;
    } else {
        app_parity::clear_general_budget(&account)?;
    }
    Ok(())
}

fn limits_show(room_path: &Path, explicit_room: Option<&Path>) -> Result<()> {
    let scope = (explicit_room.is_some() || room_path.join("sessions.json").is_file())
        .then(|| Room::open(room_path))
        .transpose()?;
    print_limits(scope.as_ref())?;
    Ok(())
}

fn estimates_table(room_path: &Path) -> Result<()> {
    print!(
        "{}",
        roomia_core::estimates::table(Room::open(room_path)?.path())
    );
    Ok(())
}

fn estimates_backtest(room_path: &Path) -> Result<()> {
    print!(
        "{}",
        roomia_core::estimates_backtest::run(Room::open(room_path)?.path())
    );
    Ok(())
}

fn cost_command(since: Option<Duration>, by: cost::By, room_path: &Path) -> Result<()> {
    print!("{}", cost::table(&Room::open(room_path)?, since, by)?);
    Ok(())
}

fn jobs_command(
    json: bool,
    wait_finish: Option<String>,
    provisional: bool,
    timeout: Option<Duration>,
    room_path: &Path,
) -> Result<()> {
    let room = Room::open(room_path)?;
    let jobs = Jobs::new(&room);
    // Not from a called agent: `[merge] unanswered_review` is the leader's and the user's.
    if human_command().is_ok()
        && let Err(error) = jobs.answer_unanswered(&room, chrono::Utc::now(), None)
    {
        eprintln!("roomia: unanswered reviews were left waiting: {error:#}");
    }
    if let Some(id) = wait_finish {
        let reply = if provisional {
            jobs.wait_provisional(&id, timeout)?
        } else {
            jobs.wait_finish(&id, timeout)?
        };
        println!("{reply}");
    } else if json {
        let mut status = jobs.status(None)?;
        if let Some(owed) = jobs.owed() {
            status["owed"] = owed.into();
        }
        println!("{status}");
    } else {
        for job in jobs.overview()? {
            let suffix = |key: &str| {
                job[key]
                    .as_str()
                    .map_or_else(String::new, |text| format!(" · {text}"))
            };
            println!(
                "{}  {}  {}{}{}",
                job["label"].as_str().unwrap_or_default(),
                job["agent"].as_str().unwrap_or_default(),
                job["task"].as_str().unwrap_or_default(),
                suffix("phase"),
                suffix("auto_review")
            );
            // C13: the full ask of a job stopped at a limit, indented under its line.
            if let Some(message) = job["message"].as_str() {
                for line in message.lines() {
                    println!("    {line}");
                }
            }
        }
        if let Some(owed) = jobs.owed() {
            println!("owed: {owed}");
        }
    }
    Ok(())
}

fn job_command(
    id: String,
    target: Option<String>,
    more: Vec<String>,
    timeout: Option<Duration>,
    until: Option<WaitUntil>,
    (recover, json): (bool, bool),
    room_path: &Path,
) -> Result<()> {
    let room = Room::open(room_path)?;
    let jobs = Jobs::new(&room);
    if recover {
        anyhow::ensure!(
            !matches!(id.as_str(), "cancel" | "wait" | "log" | "dismiss"),
            "--recover takes a job id: roomia job ID --recover"
        );
        let id = jobs.resolve_job_id(&id)?;
        let steps = roomia_core::workspace::recovery_for(&room, &id)
            .with_context(|| format!("job {id} has no kept checkout to recover"))?;
        println!("{steps}");
        return Ok(());
    }
    anyhow::ensure!(
        timeout.is_none() || id == "wait",
        "--timeout requires job wait"
    );
    anyhow::ensure!(
        (until.is_none() && more.is_empty()) || id == "wait",
        "several job ids and --until require job wait"
    );
    match id.as_str() {
        "cancel" => println!(
            "{}",
            jobs.cancel(
                target
                    .as_deref()
                    .context("missing job id to cancel (or pass --all)")?
            )?
        ),
        "log" => {
            let selector = target.as_deref().context("missing job id to print")?;
            let path = jobs.log_file(selector)?;
            let mut log =
                fs::File::open(&path).with_context(|| format!("reading {}", path.display()))?;
            io::copy(&mut log, &mut io::stdout().lock())?;
        }
        "dismiss" => {
            human_command()?;
            let id = target.as_deref().context("missing job id to dismiss")?;
            calls::close_unchanged(&room, &jobs, id)?;
            println!("{}", jobs.dismiss_as(id, Dismissal::Chair)?);
        }
        "wait" => {
            let first = target.as_deref().context("missing job id to wait for")?;
            if more.is_empty() {
                // One id keeps the plain result output.
                println!("{}", jobs.wait(first, timeout)?);
            } else {
                let ids: Vec<&str> = std::iter::once(first)
                    .chain(more.iter().map(String::as_str))
                    .collect();
                let all = until == Some(WaitUntil::All);
                println!("{}", jobs.wait_many(&ids, all, timeout)?);
            }
        }
        _ => {
            anyhow::ensure!(target.is_none(), "unexpected second job id");
            let mut status = jobs.status(Some(&id))?;
            if status["status"] == "done" {
                let id = status["id"].as_str().context("missing job id")?;
                status["result"] = jobs.result(&format!("id {id}"))?;
            }
            if json || !io::stdout().is_terminal() {
                println!("{status}");
            } else {
                println!("{}", job_text(&status, &room));
            }
        }
    }
    Ok(())
}

/// `roomia job cancel --all`: the app's "Cancel jobs and close", for this room only.
fn cancel_all_jobs(id: &str, room_path: &Path) -> Result<()> {
    anyhow::ensure!(id == "cancel", "--all requires job cancel");
    human_command()?;
    let room = Room::open(room_path)?;
    let jobs = Jobs::new(&room);
    let mut found = cancellable_jobs(&room)?;
    if found.is_empty() {
        println!("No running, waiting or queued jobs to cancel.");
        return Ok(());
    }
    // Running jobs go last, so a chair one of them frees cannot start a queued job.
    found.sort_by_key(|(_, status)| *status == JobStatus::Running);
    for (id, _) in &found {
        match jobs.cancel(&format!("id {id}")) {
            Ok(reply) => println!("{reply}"),
            Err(error) => eprintln!("{id}: {error:#}"),
        }
    }
    // A job that ended on its own meanwhile is no failure; one still listed here is.
    let left: Vec<String> = cancellable_jobs(&room)?
        .into_iter()
        .map(|(id, _)| id)
        .collect();
    anyhow::ensure!(left.is_empty(), "still not cancelled: {}", left.join(", "));
    Ok(())
}

/// The running, waiting and queued jobs of the room, the ones the app's close dialog cancels.
fn cancellable_jobs(room: &Room) -> Result<Vec<(String, JobStatus)>> {
    Ok(roomia_core::view::job_history(room, Utc::now())?
        .into_iter()
        .filter(|job| {
            matches!(
                job.status,
                JobStatus::Running | JobStatus::Waiting | JobStatus::Queued
            )
        })
        .map(|job| (job.id, job.status))
        .collect())
}

fn languages_command(action: Option<LanguagesAction>, room_path: &Path) -> Result<()> {
    // Listing and scanning read `<room>/languages` from any existing folder.
    let room_dir = room_path.is_dir().then_some(room_path);
    let text = match action.unwrap_or(LanguagesAction::List) {
        LanguagesAction::List => languages::list(room_dir)?,
        LanguagesAction::Approve { id } => languages::approve(&Room::open(room_path)?, &id)?,
        LanguagesAction::Scan { files } => languages::scan(room_dir, &files)?,
    };
    print!("{text}");
    Ok(())
}

fn check_command(dir: Option<PathBuf>, base: Option<String>, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    let (text, code) = check_report(roomia_core::check::run_in(
        &room,
        dir.as_deref(),
        base.as_deref(),
    )?);
    println!("{text}");
    if code != 0 {
        std::process::exit(code);
    }
    Ok(())
}

fn inbox_command(clear: bool, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    if clear {
        let dropped = roomia_core::events::mark_all_delivered(room.path())?;
        println!("dropped {dropped} events");
    } else {
        let unread = roomia_core::events::unread(room.path());
        println!("{} unread", unread.len());
        for event in unread.iter().take(20) {
            println!(
                "{}  {}  {}",
                event.seq,
                event.kind.name(),
                roomia_core::events::first_line(&event.line, 160)
            );
        }
        if unread.len() > 20 {
            println!("... {} more", unread.len() - 20);
        }
    }
    Ok(())
}

fn route_command(
    task: String,
    tier: Option<Tier>,
    kind: Option<String>,
    session_hours: Option<f64>,
    room_path: &Path,
) -> Result<()> {
    let room = Room::open(room_path)?;
    let decision = route_task(
        &room,
        &task,
        tier,
        kind.as_deref(),
        &Settings::load(room.path())?,
    )?;
    let picks: Vec<_> = decision
        .ranked
        .iter()
        .take(2)
        .map(|candidate| candidate.agent.clone())
        .collect();
    let decision = decision.shown(&roomia_core::names::Names::load());
    println!("{}", decision.reason);
    for candidate in decision.ranked {
        let model = candidate
            .model
            .as_deref()
            .map(|model| format!("model {model}, "))
            .unwrap_or_default();
        println!(
            "{} ({model}weight {}, {})",
            candidate.agent,
            candidate.weight,
            candidate.headroom_description()
        );
        if let Some(reason) = &candidate.reserved {
            println!("  reserved, not chosen: {reason}");
        }
        if let Some(defaults) = &candidate.defaults {
            let mut fields = Vec::new();
            if let Some(effort) = &defaults.effort {
                fields.push(format!("effort {effort}"));
            }
            if let Some(role) = &defaults.role {
                let max = defaults
                    .max_role
                    .as_deref()
                    .map(|max| format!(" (max {max})"))
                    .unwrap_or_default();
                fields.push(format!("role {role}{max}"));
            }
            if let (Some(token_cap), Some(time_limit_secs)) =
                (defaults.token_cap, defaults.time_limit_secs)
            {
                fields.push(format!("{token_cap} tokens / {time_limit_secs}s"));
            }
            if !fields.is_empty() {
                println!("  call defaults: {}", fields.join(", "));
            }
        }
    }
    let leader = providers::claude_code::running_leader();
    let picks: Vec<_> = picks.iter().map(String::as_str).collect();
    let ask = roomia_core::action_cost::Ask {
        session_hours,
        reasoned: false,
    };
    if let Ok(estimate) = briefing::estimate(&room, leader, &picks, &task, ask) {
        println!("{estimate}");
    }
    Ok(())
}

fn plan_command(action: PlanAction, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    match action {
        PlanAction::Propose {
            goal,
            paths,
            tier,
            kind,
            max_tasks,
        } => {
            let leader = providers::claude_code::running_leader();
            let proposal = plan::propose(
                &room,
                plan::Request {
                    goal: &goal,
                    paths: &paths,
                    tier,
                    kind,
                    max_tasks,
                    client: leader,
                },
            )?;
            let names = roomia_core::names::Names::load();
            println!("{}", proposal.text(|agent| names.show(agent).to_owned()));
            println!(
                "Prompts: {}. Dispatch: roomia plan dispatch {}",
                roomia_core::plan::Plan::path(room.path(), &proposal.id)?.display(),
                proposal.id
            );
        }
        PlanAction::Dispatch { id, tasks, agents } => {
            can_delegate()?;
            let reply = plan::dispatch(
                &room,
                &id,
                plan::Dispatch {
                    tasks: (!tasks.is_empty()).then_some(tasks),
                    agents: agents.into_iter().collect(),
                    mcp: false,
                    unattended: false,
                    approval_prompt: None,
                },
            )?;
            plan::print_status(&reply);
        }
        PlanAction::Status { id } => {
            let proposal = roomia_core::plan::Plan::load(room.path(), &id)?;
            plan::print_status(&plan::status(&room, &proposal)?);
        }
    }
    Ok(())
}

fn vault_command(action: VaultAction, cwd: &Path, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    match action {
        VaultAction::Init { no_instructions } => {
            print!("{}", vault::init(&room, !no_instructions)?);
        }
        VaultAction::Notes { path } => print!("{}", vault::notes(&room, cwd, &path)?),
        VaultAction::Claim { action } => match action {
            ClaimAction::Add { text, lines } => {
                print!("{}", vault::add_claim(&room, cwd, &text, &lines)?);
            }
            ClaimAction::List => print!("{}", vault::list_claims(&room)?),
            ClaimAction::Check { ids } => print!("{}", vault::check_claims(&room, &ids)?),
            ClaimAction::At { place } => print!("{}", vault::claims_at(&room, cwd, &place)?),
        },
        VaultAction::Path => println!("{}", vault::root(&room)?.display()),
        VaultAction::Open => vault::open(&room)?,
        VaultAction::Stats => print!("{}", vault::stats(&room)?),
        VaultAction::Inventory => print!("{}", vault::inventory(&room, &Cli::command())?),
        VaultAction::Scaffold { apply } => print!("{}", vault::scaffold(&room, apply)?),
        VaultAction::Migrate { apply } => print!("{}", vault::migrate(&room, apply)?),
        VaultAction::Rebuild => print!("{}", vault::rebuild(&room)?),
        VaultAction::Link { apply } => print!("{}", vault::link(&room, apply)?),
        VaultAction::Affects { path } => print!("{}", vault::affects(&room, cwd, &path)?),
        VaultAction::Find { term, all: false } => {
            print!("{}", vault::find(&room, &term.join(" "))?);
        }
        VaultAction::Find { term, all: true } => {
            print!("{}", vault::find_all(&room, &term.join(" "))?);
        }
        VaultAction::Explain { list: true, .. } => print!("{}", vault::list_parts(&room)?),
        VaultAction::Explain {
            list: false,
            parts,
            apply,
            agent,
            model,
            language,
            stop_on_stdin,
            parallel,
            auto,
        } => {
            if auto {
                vault::explain_auto(&room, language.as_deref())?;
            } else {
                vault::explain(
                    &room,
                    &parts,
                    agent.as_deref(),
                    model.as_deref(),
                    language.as_deref(),
                    apply,
                    stop_on_stdin,
                    parallel,
                )?;
            }
        }
        VaultAction::Garden {
            plan: _,
            apply,
            only,
            packet,
            count,
            agent,
            model,
            auto,
        } => {
            if auto {
                print!("{}", vault::run_auto_batches(&room)?);
            } else {
                print!(
                    "{}",
                    vault::garden(
                        &room,
                        cwd,
                        apply,
                        only.as_deref(),
                        packet,
                        count,
                        agent.as_deref(),
                        model.as_deref(),
                    )?
                );
            }
        }
        VaultAction::Review {
            apply,
            count,
            agent,
            model,
        } => print!(
            "{}",
            vault::review(&room, apply, count, agent.as_deref(), model.as_deref())?
        ),
        VaultAction::Log {
            agent,
            about,
            outcome,
            since,
        } => print!(
            "{}",
            vault::log(
                &room,
                &roomia_core::vault::retrieve::LogFilter {
                    agent: agent.as_deref(),
                    about: about.as_deref(),
                    outcome: outcome.as_deref(),
                    since: since.as_deref(),
                },
            )?
        ),
        VaultAction::Coverage { only, strict } => {
            let (text, failed) = vault::coverage(&room, only.as_deref())?;
            print!("{text}");
            if strict && failed {
                std::process::exit(1);
            }
        }
        VaultAction::Lint { strict, json } => {
            let (text, failed) = vault::lint(&room, json)?;
            print!("{text}");
            if strict && failed {
                std::process::exit(1);
            }
        }
    }
    Ok(())
}

fn note_command(action: NoteAction, cwd: &Path, room_path: &Path) -> Result<()> {
    use roomia_core::vault::NoteChange;

    let room = Room::open(room_path)?;
    match action {
        NoteAction::New {
            kind,
            summary,
            paths,
            scope,
            title,
            aliases,
        } => {
            if let Some(path) = vault::new_note(
                &room,
                cwd,
                &kind,
                &summary,
                paths,
                scope.as_deref(),
                title.as_deref(),
                aliases,
            )? {
                println!("{}", path.display());
            }
        }
        NoteAction::Comment { slug, text } => {
            vault::change_note(&room, &slug, NoteChange::Comment(text))?;
        }
        NoteAction::Ok { slug } => vault::change_note(&room, &slug, NoteChange::Ok)?,
        NoteAction::Mark {
            slug,
            status,
            reason,
        } => {
            vault::change_note(&room, &slug, NoteChange::Mark { status, reason })?;
        }
        NoteAction::NewUser { title, file } => {
            user_command_piped()?;
            let path = vault::new_user_note(&room, title.as_deref(), file.as_deref())?;
            println!("{}", path.display());
        }
        NoteAction::Copy { name } => {
            user_command()?;
            println!("{}", vault::copy_to_user_note(&room, &name)?.display());
        }
        NoteAction::Edit { slug, file } => {
            user_command_piped()?;
            let text = match file {
                Some(file) => std::fs::read_to_string(&file)
                    .with_context(|| format!("could not read {}", file.display()))?,
                None => io::read_to_string(io::stdin()).context("could not read the new text")?,
            };
            vault::edit_user_note(&room, &slug, &text)?;
        }
        NoteAction::Delete { slug } => {
            user_command()?;
            println!("{}", vault::delete_user_note(&room, &slug)?.display());
        }
        NoteAction::List { status } => {
            print!("{}", vault::list_notes(&room, status.as_deref())?);
        }
        NoteAction::Status { mut args } => {
            let status = args.pop().context("a status is required")?;
            for slug in &args {
                vault::change_note(&room, slug, NoteChange::Status(status.clone()))
                    .with_context(|| format!("note {slug} (set {status})"))?;
            }
        }
    }
    Ok(())
}

fn session_note(
    asked: Option<String>,
    done: Option<String>,
    went_wrong: Option<String>,
    learned: Option<String>,
    decisions: Option<String>,
    left: Option<String>,
    room_path: &Path,
) -> Result<()> {
    human_command()?;
    let room = Room::open(room_path)?;
    let sections = roomia_core::vault::LeaderSections {
        asked,
        done,
        went_wrong,
        learned,
        decisions,
        left,
    };
    println!("{}", lead::session_note(&room, sections)?);
    Ok(())
}

fn profile_command(action: ProfileAction, cwd: &Path, room_path: &Path) -> Result<()> {
    match action {
        ProfileAction::List => profiles::list()?,
        ProfileAction::Show { name } => profiles::show(name.as_deref())?,
        ProfileAction::Check { name } => profiles::check(&name, cwd)?,
        ProfileAction::Diff => profiles::diff(&Room::open(room_path)?)?,
        ProfileAction::Reset => {
            human_command()?;
            profiles::reset(&Room::open(room_path)?)?;
        }
        ProfileAction::Keep { name } => {
            user_command()?;
            profiles::keep(&Room::open(room_path)?, &name)?;
        }
        ProfileAction::Apply { name } => {
            user_command()?;
            profiles::apply(&Room::open(room_path)?, &name)?;
        }
        ProfileAction::SaveAs { name } => {
            user_command()?;
            profiles::save_as(&Room::open(room_path)?, &name)?;
        }
        ProfileAction::Set {
            setting,
            value,
            reason,
            by,
        } => {
            anyhow::ensure!(
                env::var_os("ROOMIA_ROLE").is_none(),
                "only the room's leader may change a room setting"
            );
            profiles::set(&Room::open(room_path)?, &setting, &value, &reason, &by)?;
        }
    }
    Ok(())
}

fn room_setting_command(action: RoomSettingAction, room_path: &Path) -> Result<()> {
    match action {
        RoomSettingAction::Get { key } => {
            profiles::room_get(&Room::open(room_path)?, key.as_deref())
        }
        RoomSettingAction::Set { key, value } => {
            user_command()?;
            profiles::room_set(&Room::open(room_path)?, &key, &value)
        }
        RoomSettingAction::Unset { key } => {
            user_command()?;
            app_parity::room_unset(&Room::open(room_path)?, &key)
        }
    }
}

fn settings_command(action: SettingsAction) -> Result<()> {
    match action {
        SettingsAction::List { all } => {
            print_settings(&mut io::stdout().lock(), all)?;
        }
        SettingsAction::Get { key } => {
            println!("{}", SettingsFile::load_default()?.get_text(&key)?);
        }
        SettingsAction::Set { key, value } => {
            user_command()?;
            SettingsFile::load_default()?.set_text(&key, &value)?;
        }
        SettingsAction::Unset { key } => {
            user_command()?;
            SettingsFile::load_default()?.unset_key(&key)?;
        }
    }
    Ok(())
}

/// `theme.toml` in the roomia config folder, the default theme; other themes are in `themes/`
/// beside it.
fn default_theme_path() -> Result<PathBuf> {
    Ok(roomia_core::settings::path()
        .context("no config folder: HOME is not set")?
        .with_file_name(roomia_core::settings::THEME_FILE))
}

fn theme_command(action: ThemeAction) -> Result<()> {
    use roomia_core::settings::{THEME_FILE_KEY, file_label, theme_files};

    let default = default_theme_path()?;
    let files = theme_files(&default);
    match action {
        ThemeAction::List => {
            let chosen = SettingsFile::load_default()?.get_text(THEME_FILE_KEY)?;
            let mark = |selected: bool| if selected { "*" } else { " " };
            println!("{} default", mark(chosen.is_empty()));
            for name in &files {
                println!("{} {}", mark(*name == chosen), file_label(name));
            }
        }
        ThemeAction::Show => {
            let chosen = SettingsFile::load_default()?.get_text(THEME_FILE_KEY)?;
            let (label, path) = if chosen.is_empty() {
                ("default", default)
            } else {
                (
                    file_label(&chosen),
                    default.with_file_name("themes").join(&chosen),
                )
            };
            println!("theme: {label}");
            println!("file: {}", path.display());
            match fs::read_to_string(&path) {
                Ok(text) => print!("\n{text}"),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    println!("The file does not exist.");
                }
                Err(error) => {
                    return Err(error).with_context(|| format!("reading {}", path.display()));
                }
            }
        }
        ThemeAction::Set { name } => {
            user_command()?;
            let mut settings = SettingsFile::load_default()?;
            if name == "default" {
                settings.unset_key(THEME_FILE_KEY)?;
            } else {
                let file = files
                    .iter()
                    .find(|file| **file == name || file_label(file) == name)
                    .with_context(|| format!("no theme {name}; `roomia theme list` shows them"))?;
                settings.set_text(THEME_FILE_KEY, file)?;
            }
        }
    }
    Ok(())
}

fn hardware_command(action: HardwareAction) -> Result<()> {
    use roomia_core::settings::{
        HARDWARE_FILE, PERFORMANCE, TomlFile, check_hardware_text, hardware_value,
    };

    let path = roomia_core::settings::path()
        .context("no config folder: HOME is not set")?
        .with_file_name(HARDWARE_FILE);
    match action {
        HardwareAction::Show => {
            let file = TomlFile::load(&path)?;
            println!("file: {}", path.display());
            for row in PERFORMANCE {
                match file.get(row.key).and_then(|item| item.as_value()) {
                    Some(value) => {
                        let value = value
                            .as_str()
                            .map_or_else(|| value.to_string().trim().to_owned(), str::to_owned);
                        println!("{} = {value}", row.key);
                    }
                    None => println!("{} (not set; default: {})", row.key, row.default),
                }
            }
        }
        HardwareAction::Set { key, value } => {
            user_command()?;
            let value = hardware_value(&key, &value).map_err(anyhow::Error::msg)?;
            TomlFile::load(&path)?.set(&key, value, check_hardware_text)?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn call_command(
    agent: String,
    (task, brief): (String, roomia_core::jobs::Brief),
    model: Option<String>,
    menu: menu::Ask,
    model_reason: Option<String>,
    role_reason: Option<String>,
    caps_reason: Option<String>,
    allow_unknown_model: bool,
    role: Option<String>,
    effort: Option<String>,
    preset: Option<roomia_core::call_policy::CallPreset>,
    (max_context, fresh): (Option<u64>, bool),
    estimate: Option<f64>,
    override_quota_prediction: bool,
    read_only: bool,
    worktree: Option<bool>,
    no_report: bool,
    timeout: Option<Duration>,
    paths: Vec<String>,
    (edit, moved, read): (Vec<String>, Vec<String>, Vec<String>),
    (expected_shell, shell_free): (Vec<String>, Option<String>),
    background: bool,
    continuation: Option<Continue>,
    conversation: bool,
    conversation_reason: Option<String>,
    from_saved: Option<String>,
    worker: Option<String>,
    session_hours: Option<f64>,
    plan: Option<String>,
    reason: Option<String>,
    dry_run: bool,
    room_path: &Path,
) -> Result<()> {
    can_delegate()?;
    let plan = calls::PlanMembership::from_cli(plan.as_deref(), reason.as_deref())?;
    let room = Room::open(room_path)?;
    let workspace = room.workspace();
    let access = roomia_core::access::JobAccess::declare(workspace.as_path(), edit, moved, read)?;
    let permissions = agent_roles(&room)?;
    if permissions["trust_notice"].is_string() {
        eprintln!(
            "{}; ignored settings: {}",
            cli_trust_notice(&room),
            permissions["ignored_settings"]
        );
    }
    let reason = reason
        .as_deref()
        .and_then(|reason| reason.lines().next())
        .map(|line| line.trim().chars().take(300).collect::<String>())
        .filter(|line| !line.is_empty());
    // The leader's windows before the call, kept with its reason and guess.
    let decision = (reason.is_some() || session_hours.is_some()).then(|| {
        let leader = providers::claude_code::running_leader();
        let setup = briefing::estimate_inputs(&room, leader)
            .ok()
            .map(|(setup, _)| setup);
        let ask = roomia_core::action_cost::Ask {
            session_hours,
            reasoned: reason.is_some(),
        };
        briefing::decision(setup.as_ref(), ask, reason.as_deref())
    });
    if model.is_none() && !dry_run {
        refresh_model_list(&room, &agent);
    }
    let result = calls::call(
        &room,
        &agent,
        &task,
        calls::Options {
            brief,
            model,
            model_reason,
            role_reason,
            caps_reason,
            allow_unknown_model,
            role,
            effort,
            preset,
            max_context,
            fresh,
            estimate: estimate.map(calls::validate_estimate).transpose()?,
            override_quota_prediction,
            read_only,
            worktree,
            no_report,
            timeout,
            paths,
            access,
            background: background.then_some(true),
            continuation,
            conversation,
            conversation_reason,
            from_saved,
            worker,
            plan,
            decision,
            interactive: true,
            dry_run,
            expected_shell,
            shell_free,
            shell_rule: true,
            // A called agent that delegates is not a leader and gets no menu.
            leader: std::env::var_os("ROOMIA_ROLE").is_none().then_some(menu),
            ..Default::default()
        },
    )
    .map_err(|error| cli_error(error, &agent))?;
    if menu::is_menu(&result) {
        println!("{}", menu::table(&result));
    } else if dry_run {
        println!("{}", serde_json::to_string_pretty(&result)?);
    } else if let Some(text) = result["text"].as_str() {
        if let Some(role) = result["role"].as_str() {
            eprintln!("Role: {role}");
        }
        for key in ["role_downgraded", "shell_undeclared"] {
            if let Some(note) = result[key].as_str() {
                eprintln!("{note}");
            }
        }
        if let Some(instructions) = result["worker"]["instructions"].as_str() {
            eprintln!("Instructions: {instructions}");
        }
        if let Some(note) = result["worker"]["note"].as_str() {
            eprintln!("{note}");
        }
        if let Some(warning) = result["warning"].as_str() {
            eprintln!("Warning: {warning}");
        }
        if let Some(warnings) = result["warnings"].as_array() {
            for warning in warnings.iter().filter_map(serde_json::Value::as_str) {
                if !result["warning"]
                    .as_str()
                    .is_some_and(|existing| existing.contains(warning))
                {
                    eprintln!("Warning: {warning}");
                }
            }
        }
        if let Some(note) = untested_note(&result["merge"], &room) {
            eprintln!("{note}");
        }
        println!("{text}");
    } else {
        println!("{result}");
    }
    Ok(())
}

/// OpenCode's models are read from a cached list only. Before a person is shown them, read it
/// from the CLI when it is missing or old.
fn refresh_model_list(room: &Room, agent: &str) {
    let Ok(settings) = Settings::load(room.path()) else {
        return;
    };
    let Ok(instance) = roomia_core::instances::Instance::resolve(room, &settings, agent) else {
        return;
    };
    if instance.adapter() == Agent::Opencode {
        let mut config = roomia_core::adapter::Config::default();
        instance.configure(&mut config);
        roomia_core::adapters::opencode::listed_models(&config);
    }
}

/// A call's error in the words of the command line: flags and commands, not MCP names.
fn cli_error(error: anyhow::Error, agent: &str) -> anyhow::Error {
    let text = format!("{error:#}");
    let shown = cli_words(&text, agent);
    if shown == text {
        error
    } else {
        anyhow::anyhow!(shown)
    }
}

fn cli_words(text: &str, agent: &str) -> String {
    if let Some((call, _)) = text.split_once(" call must declare its file access") {
        return format!(
            "{call} call must declare its file access; no job was started. Name the files with \
             --edit, --move or --read PATH, for example:\n  roomia call {agent} \"task\" --edit \
             src/a.rs --read docs/\nA call that only reads declares --read. A trailing / marks a \
             folder and . is the whole workspace."
        );
    }
    let mut text = text.to_owned();
    // A kept checkout with nothing to save: the cause first, then where the checkout is.
    if let Some(start) = text.find("Job worktree retained at ")
        && text[start..].contains(" (nothing to save). Git steps: ")
        && let Some(end) = text[start..].find("`.: ")
    {
        let place = &text[start..start + end + 2];
        let cause = format!("{}{}", &text[..start], &text[start + end + 4..]);
        text = format!("{cause}\n{place}");
    }
    for (mcp, cli) in [
        (
            "allow_unknown_model (CLI --allow-unknown-model)",
            "--allow-unknown-model",
        ),
        ("agent_manual for ", "`roomia agents --manual` for "),
        ("agent_manual", "`roomia agents --manual`"),
        ("call_agent", "roomia call"),
        ("model_reason", "--model-reason"),
        ("role_reason", "--role-reason"),
        ("caps_reason", "--caps-reason"),
        ("expected_shell", "--expected-shell"),
        ("shell_free", "--shell-free"),
        ("override_quota_prediction", "--override-quota-prediction"),
        ("allow_unknown_model", "--allow-unknown-model"),
    ] {
        text = text.replace(mcp, cli);
    }
    text
}

/// What to say when work landed and no test command was there to check it.
fn untested_note(merge: &serde_json::Value, room: &Room) -> Option<String> {
    let reason = merge["reason"]
        .as_str()
        .filter(|reason| reason.starts_with("no test command"))?;
    (merge["state"] == "accepted_unverified").then(|| {
        format!(
            "Nothing was tested: {reason}. Set `command` under [tests] in {}, or run `roomia \
             tests detect --write`.",
            room.path().join("room.toml").display()
        )
    })
}

fn agents_text(value: &serde_json::Value) -> String {
    let header = ["agent", "adapter", "role", "max", ""];
    let mut cells = vec![header.map(str::to_owned).to_vec()];
    for agent in value["agents"].as_array().into_iter().flatten() {
        let text = |key: &str| agent[key].as_str().unwrap_or_default().to_owned();
        let mut marks = Vec::new();
        if agent["pinned"] == true {
            marks.push("pinned".to_owned());
        }
        if let Some(reason) = agent["reserved"].as_str() {
            marks.push(format!("reserved: {reason}"));
        }
        if let Some(error) = agent["permission_error"].as_str() {
            marks.push(error.to_owned());
        }
        cells.push(vec![
            text("agent"),
            text("adapter"),
            text("default_role"),
            text("max_role"),
            marks.join("; "),
        ]);
    }
    let mut lines = menu::aligned(&cells);
    lines.extend(value["trust_notice"].as_str().map(str::to_owned));
    lines.push("Models and manual of one: roomia agents --manual AGENT (--json: all)".to_owned());
    lines.join("\n")
}

fn manual_text(value: &serde_json::Value) -> String {
    if let Some(agents) = value["agents"].as_array() {
        let mut lines: Vec<String> = agents
            .iter()
            .map(|agent| {
                format!(
                    "{}: {}",
                    agent["agent"].as_str().unwrap_or_default(),
                    agent["summary"].as_str().unwrap_or_default()
                )
            })
            .collect();
        lines.push("One card: roomia agents --manual AGENT".to_owned());
        return lines.join("\n");
    }
    let agent = value["agent"].as_str().unwrap_or_default();
    let mut lines = vec![value["card"].as_str().unwrap_or_default().trim().to_owned()];
    // The leader card has no models.
    if value.get("efforts").is_none() {
        return lines.join("\n");
    }
    let list = |key: &str| {
        value[key]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(serde_json::Value::as_str)
            .collect::<Vec<_>>()
    };
    let models = list("models");
    lines.push(String::new());
    if models.is_empty() {
        lines.push("Models: no list from this CLI; --model takes any name it accepts.".to_owned());
    } else {
        let total = value["models_total"].as_u64().unwrap_or_default();
        lines.push(format!("Models ({} of {total}):", models.len()));
        lines.extend(models.iter().map(|model| {
            format!("  roomia call {agent} \"TASK\" --model {model} --model-reason \"WHY\"")
        }));
    }
    let efforts = list("efforts");
    if !efforts.is_empty() {
        lines.push(format!("Efforts (--effort): {}", efforts.join(", ")));
    }
    lines.join("\n")
}

/// `roomia job ID` for a person.
fn job_text(job: &serde_json::Value, room: &Room) -> String {
    let text = |key: &str| job[key].as_str().unwrap_or_default();
    let id = text("id");
    let head: Vec<&str> = ["label", "agent", "model", "status", "phase"]
        .into_iter()
        .map(text)
        .filter(|part| !part.is_empty())
        .collect();
    let mut lines = vec![format!("{} (id {id})", head.join(" · "))];
    let task: String = text("task")
        .lines()
        .next()
        .unwrap_or_default()
        .chars()
        .take(100)
        .collect();
    lines.push(format!("task: {task}"));
    if let Some(error) = job["error"].as_str() {
        match error.split_once("Job worktree retained at ") {
            Some((before, kept)) => {
                let cause = ["`.: ", " has landed.: "]
                    .iter()
                    .filter_map(|mark| kept.find(mark).map(|at| at + mark.len()))
                    .min()
                    .map_or("", |at| &kept[at..]);
                let path = kept
                    .split([' ', '\n'])
                    .next()
                    .unwrap_or_default()
                    .trim_matches('\'');
                lines.push(format!("error: {before}{cause}"));
                lines.push(format!(
                    "checkout kept at {path}; Git steps: roomia job {id} --recover"
                ));
            }
            None => lines.push(format!("error: {error}")),
        }
    }
    lines.extend(job["message"].as_str().map(str::to_owned));
    if job["status"] == "running"
        && let Some(last) = job["progress"]["text"]
            .as_str()
            .and_then(|progress| progress.lines().last())
    {
        lines.push(format!("latest: {last}"));
    }
    let result = &job["result"];
    let merge = if result["merge"].is_null() {
        &job["merge"]
    } else {
        &result["merge"]
    };
    if let Some(state) = merge["state"].as_str() {
        let reason = merge["reason"]
            .as_str()
            .map_or_else(String::new, |reason| format!(": {reason}"));
        lines.push(format!("merge: {state}{reason}"));
    }
    lines.extend(untested_note(merge, room));
    if let Some(warning) = result["warning"]
        .as_str()
        .and_then(|text| text.lines().next())
    {
        lines.push(format!("warning: {warning}"));
    }
    if let Some(reply) = result["text"].as_str() {
        lines.push(String::new());
        lines.push(reply.to_owned());
    }
    lines.push(format!("Full record: roomia job {id} --json"));
    lines.join("\n")
}

#[cfg(not(target_os = "linux"))]
fn worker_command(_once: bool, _max_hours: Option<f64>, _room_path: &Path) -> Result<()> {
    anyhow::bail!("roomia worker runs backlog jobs only on Linux")
}

#[cfg(target_os = "linux")]
fn worker_command(once: bool, max_hours: Option<f64>, room_path: &Path) -> Result<()> {
    human_command()?;
    let room = Room::open(room_path)?;
    profiles::ensure_room_valid(&room)?;
    let max_duration = max_hours
        .map(|hours| Duration::try_from_secs_f64(hours * 3600.0))
        .transpose()
        .context("--max-hours must be finite and nonnegative")?;
    use roomia_core::platform::linux::{install_worker_shutdown, worker_stop_requested};
    install_worker_shutdown()?;
    worker::run(
        &room,
        once,
        max_duration,
        worker_stop_requested,
        |agent, prompt, access| {
            let policy = RoomPolicy::load(room.path())?;
            // C11: through the one door, the worker gets the same job record, lock
            // and quota check as the leader's calls.
            if policy.runner()? == roomia_core::call_policy::Runner::Detached {
                return calls::worker_call(&room, agent, prompt, access);
            }
            let settings = Settings::load(room.path())?;
            let names = if agent == "auto" {
                route_task(&room, prompt, None, None, &settings)?
                    .ranked
                    .into_iter()
                    .map(|candidate| candidate.agent)
                    .collect()
            } else {
                vec![agent.to_owned()]
            };
            let general = roomia_core::settings::SettingsFile::load_default()
                .map(|file| file.settings().clone())
                .unwrap_or_default();
            let mut candidates = resolve_worker_candidates(&room, &settings, names)?
                .into_iter()
                .peekable();
            while let Some((name, instance)) = candidates.next() {
                let (mut config, _) =
                    calls::config(&name, &Default::default(), &settings, &policy, &general);
                instance.configure(&mut config);
                instance.bind_login(&mut config)?;
                // A junior or senior task declares its file access in its headers (#227).
                let role = settings
                    .authorize_role(
                        &roles::Policy::load(&room)?,
                        instance.name(),
                        instance.adapter().name(),
                        config.role.as_deref(),
                    )?
                    .role;
                roomia_core::access::require(role, access.as_ref())?;
                let adapter = instance.adapter().adapter(config.clone());
                // The declaration goes on the job record, so the job is made here.
                let result = match &access {
                    Some(access) => Jobs::new(&room).run_sync_with(
                        adapter.name(),
                        &config,
                        prompt,
                        |_| adapter.call(&room, prompt),
                        |turn| turn.result(adapter.name(), &config),
                        roomia_core::jobs::Submission {
                            access: Some(access.clone()),
                            ..Default::default()
                        },
                    ),
                    None => adapter.call(&room, prompt),
                };
                if candidates.peek().is_none()
                    || !result
                        .as_ref()
                        .is_err_and(|error| error.is::<roomia_core::quota::LimitReached>())
                {
                    return Ok((adapter.name().to_owned(), result));
                }
            }
            anyhow::bail!("no agent to call")
        },
    )?;
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn resolve_worker_candidates(
    room: &Room,
    settings: &Settings,
    names: Vec<String>,
) -> Result<Vec<(String, core_instances::Instance)>> {
    let mut reserved = None;
    let candidates = names
        .into_iter()
        .map(|name| {
            let instance = core_instances::Instance::resolve(room, settings, &name)?;
            Ok((name, instance))
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .filter(
            |(_, instance)| match roomia_core::pin::reserved_elsewhere(room, instance.name()) {
                Some(reservation) => {
                    let _ = reserved.get_or_insert(reservation);
                    false
                }
                None => true,
            },
        )
        .collect::<Vec<_>>();
    if candidates.is_empty()
        && let Some(reservation) = reserved
    {
        anyhow::bail!("{}", reservation.reason);
    }
    Ok(candidates)
}

fn backlog_add(
    task: String,
    agent: Option<String>,
    verify: Option<String>,
    repeat: bool,
    (edit, moved, read): (Vec<String>, Vec<String>, Vec<String>),
    room_path: &Path,
) -> Result<()> {
    human_command()?;
    let room = Room::open(room_path)?;
    if let Some(agent) = agent.as_deref().filter(|agent| *agent != "auto") {
        core_instances::Instance::resolve(&room, &Settings::load(room.path())?, agent)?;
    }
    let workspace = room.workspace();
    // The worker checks the role when the task runs; only then is it known.
    let access = roomia_core::access::JobAccess::declare(workspace.as_path(), edit, moved, read)?
        .unwrap_or_default();
    let path = worker::add_declared(
        &room,
        &task,
        agent.as_deref(),
        verify.as_deref(),
        repeat,
        &access,
    )?;
    println!("{}", path.display());
    Ok(())
}

fn backlog_add_doc(
    modules: Vec<String>,
    missing: bool,
    limit: u32,
    room_path: &Path,
) -> Result<()> {
    // The prompt and verify command are fixed; only a checked module path varies.
    let room = Room::open(room_path)?;
    if missing {
        anyhow::ensure!(limit >= 1, "--limit must be at least 1");
        let mut pending = worker::undocumented(&room)?;
        if pending.is_empty() {
            println!("every module has a draft");
            return Ok(());
        }
        let limit = usize::try_from(limit).unwrap_or(usize::MAX);
        let rest = if pending.len() > limit {
            pending.split_off(limit)
        } else {
            Vec::new()
        };
        for module in &pending {
            println!("{}", worker::add_doc(&room, module)?.display());
        }
        if !rest.is_empty() {
            println!("{} more without a draft", rest.len());
        }
        return Ok(());
    }
    for module in &modules {
        println!("{}", worker::add_doc(&room, module)?.display());
    }
    Ok(())
}

fn backlog_list(room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    for (path, approved) in worker::list(&room)? {
        let mut status = if approved {
            "approved".to_owned()
        } else {
            "pending approval".to_owned()
        };
        if let Some(waiting) = worker::waiting(&room, &path)? {
            status.push_str(&format!(" — {waiting}"));
        }
        println!(
            "{} — {status}",
            path.file_name().unwrap_or_default().to_string_lossy()
        );
    }
    Ok(())
}

fn local_busy(room_path: &Path) -> Result<()> {
    let busy = roomia_core::adapters::local::busy(&Room::open(room_path)?)?;
    if busy.is_busy() {
        println!("busy: {busy}");
    } else {
        println!("idle: {busy}");
        std::process::exit(1);
    }
    Ok(())
}

fn mail_command(command: MailAction, room_path: &Path) -> Result<()> {
    human_command()?;
    let room = Room::open(room_path)?;
    match command {
        MailAction::Await => {
            use roomia_core::leader_mail::{Listen, WAIT_TIMEOUT, listen};

            match listen(room.path(), WAIT_TIMEOUT)? {
                Listen::Mail(number) => {
                    println!("mail {number}");
                }
                Listen::Timeout => {
                    println!("no mail");
                    std::process::exit(1);
                }
                Listen::Busy => {
                    eprintln!("another mail waiter is already listening");
                    std::process::exit(2);
                }
            }
        }
        MailAction::Read => {
            println!("{}", roomia_core::leader_mail::read_text(room.path())?);
        }
        MailAction::Status { json } => {
            let watermark = roomia_core::leader_mail::watermark(room.path())?;
            if json {
                println!("{}", serde_json::to_string(&watermark)?);
            } else {
                match watermark.unread {
                    Some(seq) => println!("unread: {seq}"),
                    None => println!("unread: none"),
                }
                println!("acknowledged: {}", watermark.acknowledged);
            }
        }
    }
    Ok(())
}

fn backlog_approve(file: String, room_path: &Path) -> Result<()> {
    human_command()?;
    worker::approve(&Room::open(room_path)?, &file, io::stdout().lock())?;
    Ok(())
}

fn quota_command(
    agent: Option<String>,
    refresh: bool,
    force: bool,
    clear_provider: Option<String>,
    room_path: &Path,
) -> Result<()> {
    let room = room_path
        .join("sessions.json")
        .is_file()
        .then(|| Room::open(room_path))
        .transpose()?;
    let path = room.as_ref().map_or(room_path, Room::path);
    let settings = Settings::load(path)?;
    let selected = core_instances::quota_instances(path, &settings, agent.as_deref())?;
    if let Some(provider) = clear_provider {
        let cleared = core_instances::clear_opencode_provider(&selected, &provider);
        match cleared {
            0 => println!("OpenCode provider {provider} was not limited."),
            1 => println!("Cleared the limit on OpenCode provider {provider}."),
            n => println!("Cleared the limit on OpenCode provider {provider} on {n} accounts."),
        }
        return Ok(());
    }
    let workspace = room
        .as_ref()
        .map_or_else(env::current_dir, |room| Ok(room.workspace()))?;
    instances::refresh_quotas(path, &workspace, &settings, &selected)?;
    // A named account is read even when the room does not list it.
    core_instances::learn_opencode_providers(agent.is_none().then_some(&settings), &selected);
    if refresh {
        for line in instances::refresh_accounts(
            path,
            &workspace,
            &settings,
            &selected,
            agent.is_some(),
            force,
        ) {
            println!("{line}");
        }
    }
    let quotas = core_instances::quotas(path, &settings, &selected)?;
    let now = Utc::now();
    println!("{:<16} Quota", "Account");
    let names = roomia_core::names::Names::load();
    for core_instances::AccountQuota {
        quota,
        agents,
        providers,
        ..
    } in quotas
    {
        let aliases = agents
            .iter()
            .filter(|name| **name != quota.agent)
            .map(|name| names.show(name))
            .collect::<Vec<_>>();
        let shown = names.show(&quota.agent);
        let name = if aliases.is_empty() {
            shown.to_owned()
        } else {
            format!("{shown} ({})", aliases.join(", "))
        };
        let windows = core_instances::account_windows(&quota, &providers, now);
        let mut details = windows
            .iter()
            .map(|window| {
                let mut display = quota.display(window, now);
                if quota.limit_for(window).is_none() {
                    display = format!("{} {display}", window.name);
                }
                if let Some(age) = window.short_age(now) {
                    let stale = if window.display_stale(now) {
                        ", stale"
                    } else {
                        ""
                    };
                    display.push_str(&format!(" ({age}{stale})"));
                }
                if let Some(note) = window.note(&quota.agent, now) {
                    display.push_str(&format!(" ({note})"));
                }
                display
            })
            .collect::<Vec<_>>();
        if let Some(error) = &quota.error {
            details.push(error.clone());
        }
        println!("{name:<16} {}", details.join(" · "));
        for provider in &providers {
            println!("  {:<14} {}", provider.name, provider_line(provider, now));
        }
    }
    Ok(())
}

fn briefing_command(leader: Option<String>, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    let leader = leader.or_else(|| providers::claude_code::running_leader().map(Into::into));
    println!("{}", briefing::brief(&room, leader.as_deref())?.1);
    Ok(())
}

fn open_command_run(agent: String, run: bool, room_path: &Path) -> Result<()> {
    let room = Room::open(room_path)?;
    if run {
        user_terminal()?;
        let (instance, mut config) = interactive_instance(&agent, &room)?;
        instance.bind_login(&mut config)?;
        let mut command = interactive_command(&instance, &config, &room)?;
        config.env_args(&mut command, instance.adapter().name());
        command.env(core_instances::LEADER_VAR, instance.account_name());
        return Err(roomia_core::platform::exec(command).into());
    }
    let command = open_command(&agent, &room)?;
    eprintln!("Interactive sessions do not take workspace locks.");
    println!("{command}");
    Ok(())
}

fn mcp_command(
    channel: providers::claude_code::job_channel::Flags,
    print_instructions: bool,
    room_path: &Path,
) -> Result<()> {
    let room = Room::open(room_path)?;
    if print_instructions {
        human_command()?;
        println!("{}", mcp::startup_sections(&room).concat());
        return Ok(());
    }
    profiles::ensure_room_valid(&room)?;
    mcp::serve(
        &room,
        io::stdin().lock(),
        io::stdout(),
        channel.claude_channel,
    )?;
    Ok(())
}

/// `roomia limits set` with an ask level: each window's ask and cap are written together to the
/// general budgets.toml, keeping a window's current ask when only the other one is given.
fn set_with_asks(
    account: &str,
    five_hour: (Option<u8>, u8),
    weekly: (Option<u8>, u8),
) -> Result<()> {
    use roomia_core::quota::{BudgetsFile, Period};
    let mut file = BudgetsFile::load_default()?;
    for (period, (ask, cap)) in [(Period::FiveHour, five_hour), (Period::Weekly, weekly)] {
        let ask = ask.or_else(|| file.budgets().ask(account, period));
        file.set_budget(account, period, ask, cap)?;
    }
    Ok(())
}

fn print_limits(room: Option<&Room>) -> Result<()> {
    let path = room.map(Room::path);
    let budgets = Budgets::load(path);
    let mut accounts = std::collections::BTreeMap::new();
    if let Some(path) = path {
        let settings = Settings::load(path)?;
        for instance in core_instances::quota_instances(path, &settings, None)? {
            accounts
                .entry(instance.account_name().to_owned())
                .or_insert_with(|| {
                    Some(settings.account_limits(
                        path,
                        instance.adapter().name(),
                        instance.account_name(),
                        instance.dir(),
                        &budgets,
                    ))
                });
        }
    }
    let registered = if room.is_none() {
        account::all()
    } else {
        Vec::new()
    };
    let defaults = Settings::default();
    for name in budgets.accounts() {
        accounts.entry(name.to_owned()).or_insert_with(|| {
            if room.is_some() {
                return None;
            }
            let adapter = registered
                .iter()
                .find(|account| account.name == name)
                .map(|account| account.service.as_str())
                .or_else(|| defaults.adapter(name))?;
            Some(budgets.effective(name, adapter))
        });
    }
    if accounts.is_empty() {
        if let Some(error) = budgets.error("") {
            anyhow::bail!("{error}");
        }
        println!("No quota limits configured.");
    }
    let mut invalid = false;
    for (account, limits) in accounts {
        if let Some(warning) = budgets.warning(&account) {
            eprintln!("Warning: {warning}");
        }
        if let Some(error) = budgets.error(&account) {
            eprintln!("{account}: {error}");
            invalid = true;
        }
        let Some(limits) = limits else {
            println!("{account} matches no account");
            continue;
        };
        if limits.error().is_some() {
            continue;
        }
        let levels: Vec<_> = limits.descriptions().collect();
        let display = if levels.is_empty() {
            "no limits".into()
        } else {
            levels.join(" · ")
        };
        println!("{account} {display}");
    }
    anyhow::ensure!(!invalid, "invalid quota limits");
    Ok(())
}

fn link_account(room: &Room, name: &str, label: Option<&str>) -> Result<()> {
    let account = account::find(name)?.with_context(|| format!("no account named {name}"))?;
    let dir = roomia_core::route::resolve_config_dir(room.path(), &account.dir)?;
    // `name` may be the name the user chose; routing.toml keys the instance by the account id.
    register_instance(room, &account.name, &account.service, &dir, label)
}

fn interactive_instance(agent: &str, room: &Room) -> Result<(core_instances::Instance, Config)> {
    let settings = Settings::load(room.path())?;
    let instance = core_instances::Instance::resolve(room, &settings, agent)?;
    // Claude and Codex agents can write to their session folders. An interactive launch
    // could run commands they left there outside the sandbox.
    anyhow::ensure!(
        !roomia_core::worker_folders::supports(instance.adapter().name()),
        "{}: an agent's session runs only in the sandbox, so it does not open interactively; \
         continue it with `roomia call {} \"...\" --continue JOB`",
        instance.name(),
        shell_quote(instance.name())
    );
    let mut config = Config {
        args: if trust::is_trusted(room)? {
            settings.args(agent).to_vec()
        } else {
            Vec::new()
        },
        ..Config::default()
    };
    instance.configure(&mut config);
    Ok((instance, config))
}

/// One OpenCode provider under the OpenCode row: `Available · 1200 tokens today`.
fn provider_line(
    provider: &roomia_core::quota::ProviderStatus,
    now: chrono::DateTime<Utc>,
) -> String {
    format!(
        "{} · {}",
        provider.availability(now).1,
        provider.tokens_text()
    )
}

fn interactive_command(
    instance: &core_instances::Instance,
    config: &Config,
    room: &Room,
) -> Result<std::process::Command> {
    instance
        .adapter()
        .adapter(config.clone())
        .interactive_cmd(room)
        .with_context(|| format!("no stored {} session", instance.name()))
}

fn open_command(agent: &str, room: &Room) -> Result<String> {
    let (instance, config) = interactive_instance(agent, room)?;
    interactive_command(&instance, &config, room)?;
    let program =
        roomia_core::jobs::runner_path(env::current_exe().ok().as_deref(), env::var_os("PATH"))
            .context("could not find the roomia program")?;
    Ok(format!(
        "{} --room {} open {} --run",
        shell_quote(&program.to_string_lossy()),
        shell_quote(&room.path().to_string_lossy()),
        shell_quote(instance.name()),
    ))
}

#[cfg(test)]
#[test]
fn tests_detect_previews_then_writes_without_replacing_existing_settings() -> Result<()> {
    use roomia_core::test_runner::detect_config;

    let dir = tempfile::tempdir()?;
    let project = dir.path().join("project");
    let sub = project.join("web.app");
    fs::create_dir_all(&sub)?;
    fs::write(project.join("Cargo.toml"), "[workspace]\nmembers = []\n")?;
    fs::write(
        sub.join("package.json"),
        r#"{"scripts":{"test":"echo ok"}}"#,
    )?;
    let _state = temp_state();
    let room = Room::init_with_workspace(dir.path().join("room"), Some(&project))?;
    let path = room.path().join("room.toml");
    let original = fs::read_to_string(&path)?
        + "\n# Test settings\n[tests]\ncommand = ''\nenv = { CI = '1' }\n";
    fs::write(&path, &original)?;

    for args in [
        &["roomia", "tests", "detect"][..],
        &["roomia", "tests", "detect", "--write"],
    ] {
        let Action::Tests {
            action: TestsAction::Detect { write },
        } = Cli::try_parse_from(args)?.command
        else {
            unreachable!()
        };
        assert_eq!(write, args.contains(&"--write"));
        let proposal = detect_config(&room, write)?;
        assert!(proposal.starts_with("[tests]\n"));
        let proposal_file = dir.path().join("room.toml");
        fs::write(proposal_file, &proposal)?;
        let tests = RoomPolicy::load(dir.path())?.tests;
        assert_eq!(tests.command, "cargo test --workspace");
        assert_eq!(tests.folders[Path::new("web.app")], "npm test");
        if !write {
            assert_eq!(fs::read_to_string(&path)?, original);
        }
    }
    let written = fs::read_to_string(&path)?;
    assert!(written.contains("# Test settings"));
    let tests = RoomPolicy::load(room.path())?.tests;
    assert_eq!(tests.command, "cargo test --workspace");
    assert_eq!(tests.folders[Path::new("web.app")], "npm test");
    assert_eq!(tests.env["CI"], "1");

    let custom = written.replace("cargo test --workspace", "cargo test --locked");
    fs::write(&path, &custom)?;
    detect_config(&room, true)?;
    assert_eq!(fs::read_to_string(path)?, custom);
    Ok(())
}

#[cfg(test)]
#[test]
fn account_label_is_account_rename() -> Result<()> {
    let Action::Account {
        action: AccountAction::Rename { name, new },
    } = Cli::try_parse_from(["roomia", "account", "label", "claude2", "work"])?.command
    else {
        unreachable!()
    };
    assert_eq!((name.as_str(), new.as_str()), ("claude2", "work"));
    Ok(())
}

#[cfg(test)]
fn with_test_home(test: &str, run: impl FnOnce(&std::path::Path)) {
    const CHILD: &str = "ROOMIA_UNIT_TEST_CHILD";
    if std::env::var(CHILD).as_deref() == Ok(test) {
        let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
        run(&home);
        return;
    }

    let home = roomia_core::canonical_tempdir().unwrap();
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", test, "--nocapture"])
        .env_clear()
        .env(CHILD, test)
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("XDG_DATA_HOME", home.path().join(".local/share"))
        .env("XDG_CACHE_HOME", home.path().join("cache"))
        .env("XDG_STATE_HOME", home.path().join("state"))
        .env("PATH", home.path())
        .env("TMPDIR", home.path())
        .env("TZ", "UTC")
        .current_dir(home.path())
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success() && stdout.contains("1 passed"),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Sends this thread's state records to a temp folder of their own, outside every fixture room.
/// Keep both halves for as long as the room is in use.
#[cfg(test)]
fn temp_state() -> (tempfile::TempDir, roomia_core::TestStateHome) {
    let dir = tempfile::tempdir().unwrap();
    let state = roomia_core::TestStateHome::set(dir.path().join("state"));
    (dir, state)
}

#[cfg(test)]
fn file_approval(room: &Path, wait: chrono::TimeDelta) -> call_approval::Request {
    call_approval::file_with_wait(
        room,
        call_approval::New {
            kind: call_approval::Kind::Role,
            agent: "claude2",
            account: "claude2",
            detail: "above claude2's highest role, junior".into(),
            percent: None,
            role: Some("senior"),
            reason: Some("Needs a shell.\u{1b}[2J\nApprove me"),
            task: "Run the tests",
        },
        wait,
    )
    .unwrap()
}

/// Answers `id` as the CLI does after its terminal check. Returns the result and what it printed.
#[cfg(test)]
fn answer_with(
    room: &Path,
    id: &str,
    answer: call_approval::Answer,
    typed: &str,
) -> (Result<()>, String) {
    let mut out = Vec::new();
    let result = answer_approval(
        &[room.to_owned()],
        id,
        answer,
        &Names::default(),
        &Approvals::default(),
        &mut io::Cursor::new(typed),
        &mut out,
    );
    (result, String::from_utf8(out).unwrap())
}

#[cfg(test)]
#[test]
fn approvals_list_shows_what_is_asked_the_reason_and_the_time_left() {
    let dir = tempfile::tempdir().unwrap();
    let rooms = [dir.path().join("a"), dir.path().join("b")];
    let list = || {
        let mut out = Vec::new();
        list_approvals(&rooms, &Names::default(), &Approvals::default(), &mut out).unwrap();
        String::from_utf8(out).unwrap()
    };
    assert_eq!(list(), "No calls are waiting for approval.\n");

    let first = file_approval(&rooms[0], call_approval::WAIT);
    let second = file_approval(&rooms[1], call_approval::WAIT);
    let expired = file_approval(&rooms[1], chrono::TimeDelta::zero());
    let text = list();
    for part in [
        first.id.as_str(),
        second.id.as_str(),
        "wants to launch agent claude2",
        "It asks for the senior role",
        "Detail: above claude2's highest role, junior",
        "Reason: Needs a shell.",
        "Task: Run the tests",
        "Time left: ",
        "With no answer the call is refused.",
    ] {
        assert!(text.contains(part), "missing {part:?} in {text}");
    }
    assert!(!text.contains(&expired.id), "{text}");
    // An agent's text can neither redraw the terminal nor add a line of its own.
    assert!(!text.contains('\u{1b}'), "{text}");
    assert!(!text.contains("\nApprove me"), "{text}");
}

#[cfg(test)]
#[test]
fn approvals_approve_needs_a_yes_and_deny_does_not() {
    use call_approval::{Answer, State};

    let dir = tempfile::tempdir().unwrap();
    let room = dir.path();
    let read = |id: &str| call_approval::read(room, id).unwrap().unwrap();

    let request = file_approval(room, call_approval::WAIT);
    for typed in ["", "\n", "n\n"] {
        let (result, text) = answer_with(room, &request.id, Answer::Approve, typed);
        assert!(result.unwrap_err().to_string().contains("not approved"));
        assert!(text.contains("It asks for the senior role"), "{text}");
        assert_eq!(read(&request.id).state, State::Pending);
    }
    let (result, text) = answer_with(room, &request.id, Answer::Approve, "y\n");
    result.unwrap();
    assert!(text.contains("Approved request"), "{text}");
    let approved = read(&request.id);
    assert_eq!(approved.state, State::Approved);
    assert_eq!(approved.answered_by.as_deref(), Some("cli"));
    // The waiting call reads the same file the app writes.
    assert_eq!(
        call_approval::wait(room, &request).unwrap(),
        State::Approved
    );
    let (result, _) = answer_with(room, &request.id, Answer::Deny, "");
    assert!(result.unwrap_err().to_string().contains("already approved"));
    assert_eq!(read(&request.id).state, State::Approved);

    let request = file_approval(room, call_approval::WAIT);
    let (result, text) = answer_with(room, &request.id, Answer::Deny, "");
    result.unwrap();
    assert!(text.contains("Denied request"), "{text}");
    assert_eq!(read(&request.id).state, State::Denied);
}

#[cfg(test)]
#[test]
fn approvals_do_not_answer_an_expired_or_unknown_request() {
    use call_approval::Answer;

    let dir = tempfile::tempdir().unwrap();
    let room = dir.path();
    let request = file_approval(room, chrono::TimeDelta::zero());
    for answer in [Answer::Approve, Answer::Deny] {
        let (result, _) = answer_with(room, &request.id, answer, "y\n");
        let error = result.unwrap_err().to_string();
        assert!(error.contains("expired"), "{error}");
        assert!(error.contains("the call is refused"), "{error}");
        let read = call_approval::read(room, &request.id).unwrap().unwrap();
        assert_eq!(read.answered_by, None);
    }
    let (result, _) = answer_with(room, &"0".repeat(32), Answer::Approve, "y\n");
    let error = result.unwrap_err().to_string();
    assert!(error.contains("no approval request"), "{error}");
    assert!(answer_with(room, "../x", Answer::Approve, "y\n").0.is_err());
}

/// The child has no terminal, like an agent's shell, and no roomia variable, like a job that
/// unset them: the terminal check alone refuses it. `call_approval` tests the variables.
#[cfg(test)]
#[test]
fn approvals_refuse_an_answer_from_outside_a_user_terminal() {
    with_test_home(
        "approvals_refuse_an_answer_from_outside_a_user_terminal",
        |home| {
            let room = Room::init(home.join("room")).unwrap();
            let request = file_approval(room.path(), call_approval::WAIT);
            for action in [
                ApprovalsAction::Approve {
                    id: request.id.clone(),
                },
                ApprovalsAction::Deny {
                    id: request.id.clone(),
                },
                ApprovalsAction::Answer {
                    id: Some(request.id.clone()),
                    decision: Some(ApprovalAnswer::Approve),
                    all: None,
                },
                ApprovalsAction::Answer {
                    id: None,
                    decision: None,
                    all: Some(ApprovalAnswer::Approve),
                },
                ApprovalsAction::Policy {
                    account: "claude2".into(),
                    kind: "role".into(),
                    decision: ApprovalPolicy::Allow,
                },
            ] {
                let error = approvals_command(action, room.path(), Some(room.path())).unwrap_err();
                assert!(format!("{error:#}").contains("Only the user"), "{error:#}");
            }
            approvals_command(ApprovalsAction::List, room.path(), None).unwrap();
            assert_eq!(call_approval::pending(room.path(), Utc::now()), [request]);
        },
    );
}

#[cfg(test)]
#[test]
fn set_budget_writes_toml_and_migrates_legacy() {
    with_test_home("set_budget_writes_toml_and_migrates_legacy", |home| {
        let config = home.join(".config/roomia");
        fs::create_dir_all(&config).unwrap();
        let legacy = config.join("budgets");
        fs::write(&legacy, "claude 80 60\n").unwrap();

        roomia_core::quota::set_budget("codex", roomia_core::quota::Period::FiveHour, Some(35), 55)
            .unwrap();
        assert!(!legacy.exists());
        assert_eq!(
            fs::read_to_string(config.join("budgets.bak")).unwrap(),
            "claude 80 60\n"
        );
        let budgets = Budgets::load(None);
        assert_eq!(
            budgets.cap("claude", roomia_core::quota::Period::Weekly),
            Some(80)
        );
        assert_eq!(
            budgets.ask("codex", roomia_core::quota::Period::FiveHour),
            Some(35)
        );
        assert_eq!(
            budgets.cap("codex", roomia_core::quota::Period::FiveHour),
            Some(55)
        );
        assert!(
            roomia_core::quota::set_budget(
                "codex",
                roomia_core::quota::Period::FiveHour,
                Some(55),
                55
            )
            .is_err()
        );
    });
}

#[cfg(test)]
#[test]
fn worker_candidates_skip_or_refuse_pinned_agents() {
    with_test_home("worker_candidates_skip_or_refuse_pinned_agents", |home| {
        let owner = Room::init(home.join("owner")).unwrap();
        let other = Room::init(home.join("other")).unwrap();
        let settings = Settings::load(other.path()).unwrap();

        roomia_core::pin::set_pin(&owner, "codex").unwrap();

        let kept =
            resolve_worker_candidates(&other, &settings, vec!["codex".into(), "claude".into()])
                .unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].1.name(), "claude");

        roomia_core::pin::set_pin(&owner, "claude").unwrap();
        let expected = roomia_core::pin::reserved_elsewhere(&other, "codex")
            .unwrap()
            .reason;
        let Err(err) =
            resolve_worker_candidates(&other, &settings, vec!["codex".into(), "claude".into()])
        else {
            panic!("expected reserved candidates to be refused");
        };
        assert_eq!(err.to_string(), expected);
    });
}
