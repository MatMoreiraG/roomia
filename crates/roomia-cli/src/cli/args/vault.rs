use std::path::PathBuf;

use clap::{Subcommand, ValueEnum};

/// The pages `vault rebuild` writes.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum PageCategory {
    /// Day pages (`bulletin/`).
    Days,
    /// Agent pages (`agents/`).
    Agents,
}

/// The notes `vault garden` writes.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum GardenCategory {
    /// Stubs, never written.
    Empty,
    /// Written notes queued again.
    Stale,
}

/// The notes `vault review` reviews.
#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub(crate) enum ReviewCategory {
    /// Never reviewed.
    Never,
    /// Changed since their last review.
    Changed,
}

#[derive(Subcommand)]
pub(crate) enum VaultAction {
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
    Rebuild {
        /// Only these pages (days, agents); both when omitted.
        #[arg(long = "category", value_name = "KIND", value_delimiter = ',')]
        categories: Vec<PageCategory>,
    },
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
        /// Only these notes (empty, stale); both when omitted. Applied before `--count`.
        #[arg(long = "category", value_name = "KIND", value_delimiter = ',')]
        categories: Vec<GardenCategory>,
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
            conflicts_with_all = [
                "plan", "apply", "only", "categories", "packet", "count", "agent", "model"
            ]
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
        /// Only these notes (never, changed); both when omitted. Applied before `--count`.
        #[arg(long = "category", value_name = "KIND", value_delimiter = ',')]
        categories: Vec<ReviewCategory>,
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
pub(crate) enum ClaimAction {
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
pub(crate) enum NoteAction {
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
pub(crate) enum SessionAction {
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
