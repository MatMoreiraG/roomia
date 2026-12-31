use clap::{Subcommand, ValueEnum};

use super::parse_agent_name;

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum WaitUntil {
    First,
    All,
}

#[derive(Subcommand)]
pub(crate) enum JobsAction {
    /// Submit a turn to a job's open conversation in the background. Prints a receipt on success.
    Reply {
        /// Thread id (job id) to reply to.
        thread: String,
        /// Message text to send.
        #[arg(allow_hyphen_values = true)]
        message: String,
        /// Operation id to reuse when retrying the same send. A fresh id is generated if omitted.
        #[arg(long, value_name = "ID")]
        operation: Option<String>,
        /// Author of the turn: person, leader, agent, or roomia.
        #[arg(long, default_value = "person")]
        author: String,
        /// Use the strict quota check (also refuses a window that reads 100%).
        #[arg(long)]
        strict: bool,
    },
    /// Show the status of a job thread: its turns and their delivery states.
    Status {
        /// Thread id (job id) to show.
        thread: String,
        /// Print the thread as JSON.
        #[arg(long)]
        json: bool,
    },
    /// Cancel a pending or running turn in a job thread.
    Cancel {
        /// Thread id (job id) containing the turn.
        thread: String,
        /// Turn id to cancel.
        turn: u64,
    },
}

#[derive(Subcommand)]
pub(crate) enum PlanAction {
    /// Split GOAL over PATHS (files or folders): tasks with disjoint paths run together,
    /// overlapping ones in order. No model call and nothing is dispatched.
    Propose {
        /// Goal to split into tasks.
        #[arg(allow_hyphen_values = true)]
        goal: String,
        /// Files or folders the tasks must not share.
        #[arg(required = true)]
        paths: Vec<String>,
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
pub(crate) enum WorktreesAction {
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
pub(crate) enum MergeAction {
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
    /// Have one agent read every unreviewed job, waiting for review or landed. Without --apply
    /// only print which jobs and about how many tokens. It approves and lands nothing. Leader or
    /// user.
    AiReview {
        /// The reviewing agent; the automatic reviewer's choice without one.
        #[arg(long, default_value = "")]
        agent: String,
        /// Call the agent.
        #[arg(long)]
        apply: bool,
        /// Only these jobs, with --apply.
        ids: Vec<String>,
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
        /// of the job stays. Only from your own terminal.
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
pub(crate) enum EstimatesAction {
    /// Replay the room's finished jobs and rank ways to predict a job's duration by the spread
    /// of their error. Only reports; the estimator is unchanged.
    Backtest,
}

#[derive(Subcommand)]
pub(crate) enum BacklogAction {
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
pub(crate) enum LocalAction {
    /// Exit 0 and say why when the local server is in use (a slot is processing or a roomia
    /// local job holds a chair); exit 1 when it is idle.
    Busy,
}

#[derive(Subcommand)]
pub(crate) enum MailAction {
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
pub(crate) enum WorkerAction {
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
