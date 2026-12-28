//! Session notes built from job metadata: the report parser, the job's session note, its
//! *Attempts* region, and the day (`bulletin/`) and agent (`agents/`) pages that list sessions.
//!
//! # The report
//!
//! A job's final reply is its report: lines labelled `Done:`, `Went wrong:`, `Learned:`,
//! `Decisions:` and `Left:`. [`parse_report`] reads it with these rules, each the simplest that
//! satisfies every fixture in `fixtures/reports/`:
//!
//! - **Labels.** A line is a label line when, after an optional bullet (`- `, `* `, `+ `, `1. `,
//!   `1) `) and optional emphasis (`*`, `**`, `_`, `__`), it starts with a label name in any
//!   letter case, then optional closing emphasis, then `:`. So `**Done:**`, `**Done**:`,
//!   `- Done:`, `done:` and `__Left__:` are all labels. `Decision:` reads as `Decisions:`.
//!   `Leftover:` or `Done -` are not labels.
//! - **Code fences.** Lines inside a ```` ``` ```` or `~~~` fence are never labels; they are
//!   ordinary text.
//! - **Continuation.** A text line right below a label line (no blank line between) belongs to
//!   that label. A blank line is allowed between two labels.
//! - **Where the report ends.** The report is the last run of label lines. A run ends at a
//!   trailing fact section, a markdown heading, or the first text line after a blank line. Chatter after a
//!   blank line is therefore not part of the report; chatter glued to the last label line is.
//! - **`## Report`.** A heading whose text is `Report` (any level, any case, optional `:`) just
//!   before the run is dropped from the answer. Any heading ends a run.
//! - **Answer.** The text before the run (minus that heading) is the answer, kept for the
//!   *Reply* section. Without a report the whole reply is the answer.
//! - **Empty labels.** A label with no text and no continuation lines counts as absent.
//! - **Absent values.** `done`, `went_wrong`, `decisions` and `left` are `None` (JSON `null`) when
//!   absent, never `""`.
//! - **Learned.** A list of raw strings, one per non-empty line (label line and continuation
//!   lines), with bullets stripped. Routing `name: fact` is left to `route.rs`; the parser does
//!   not split items into objects.
//! - **Other labels.** Text is joined with line breaks, bullets stripped. A label repeated in the
//!   run appends to the first.
//! - **State.** `full` when Done and Left are present, `partial` when any label is present,
//!   `missing` when none is; `off` only when the call asked for no report ([`Report::off`]).
//!
//! # The session note
//!
//! `sessions/YYYY-MM/Job <id> (<date>).md`, where the date is the day the job was first
//! recorded, so retries update the same note. Properties follow [`Kind::Session`] in
//! `schema.rs`. The note is code-written (`writer: roomia`) and rebuilt on every record from the
//! job and its full reply (`jobs/<id>.md`):
//!
//! - the summary: the first sentence of Done (also one outside the parsed report), else
//!   `Asked: ` and the first sentence of the task. A failed job's summary starts with
//!   `Error: ` and the cause;
//! - *Header* (region `header`): the full task as a quote block, agent, model, effort, role,
//!   chair, leader run, plan, outcome, duration, tokens, merge, error, violation, workspace
//!   warning, changed files, and a raw link to `jobs/<id>.md`;
//! - *Attempts* (region `attempts`): one table row per attempt. Rows of earlier attempts are
//!   read back from the existing note and kept as they were; only the current attempt's row is
//!   written. A merge retry raises the attempt number (`Jobs::begin_merge_retry`), so a blocked
//!   first attempt stays visible next to the merged second one;
//! - the agent's sections (Done, Went wrong, Learned, Decisions, Left), only those present;
//! - *Reply* (region `reply`, first 60 lines): the answer given before the report, when there is
//!   one (the answer of a read-only job, typically);
//! - *Raw reply* (region `raw-reply`, first 40 lines): only when the report is missing.
//!
//! Day pages (`bulletin/<date>.md`, region `sessions`) and agent pages (`agents/<account>.md`,
//! region `jobs`, newest [`AGENT_JOBS`] rows) are regenerated from the session notes on disk.
//! A page that exists with another writer is left alone.
//!
//! # Leader session notes
//!
//! `roomia session note` ([`Vault::leader_note`]) writes `Session N (date)`: the leader's six
//! sections (only those given), and *Jobs in this session* (region `jobs`, ids also in the
//! `jobs` property). N is one more than the highest of the notes on disk and
//! `vault-index.json`'s `leader_sessions`. A run lists its own jobs (`parent_session`) that no
//! earlier note listed, so overlapping leaders never take each other's jobs. A leader without
//! a run id gets jobs with no `parent_session`, not listed yet, started after the latest leader
//! note (else the run's start, else the last 24 hours). When `roomia lead` exits,
//! [`Vault::leader_exit`] writes a skeleton (`writer: roomia`, summarized by its job counts, or
//! [`NO_SUMMARY`] without jobs) if the run wrote no note or dispatched jobs after its last one.
//! Day pages list leader sessions too.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write as _,
    fs,
    path::Path,
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, FixedOffset, Local, Utc};

use crate::room::atomic_write;

use super::{
    CODE_WRITER, Vault,
    generated::{get_region, set_region},
    job::JobNote,
    link::Repair,
    note::{Frontmatter, Note, SUMMARY_CHARS, Value},
    schema::{self, COMMON_PROPERTIES, Kind, Source},
};

/// Lines of the answer kept in *Reply*.
const REPLY_LINES: usize = 60;
/// Lines of the reply kept in *Raw reply*.
const RAW_REPLY_LINES: usize = 40;
/// Most characters of a failure's cause in a summary.
const CAUSE_CHARS: usize = 120;
/// How `Worktree::recovery` starts the text it puts before the cause of a failure.
const RETAINED: &str = "Job worktree retained at ";
/// How `activity::failure_note` starts; the list of files and the cause follow, each after `: `.
const LEFT_FILES: &str = "The job changed or created these files before it failed";
/// Rows an agent page lists.
pub(crate) const AGENT_JOBS: usize = 50;
const ATTEMPTS_HEAD: &str = "| # | Finished | Outcome | Error | Tokens | Went wrong |\n\
                             |---|---|---|---|---|---|";

/// How much of the report the reply carried.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReportState {
    Full,
    Partial,
    Missing,
    Off,
}

impl ReportState {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Partial => "partial",
            Self::Missing => "missing",
            Self::Off => "off",
        }
    }
}

/// A job's report, parsed from its final reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Report {
    pub state: ReportState,
    /// The text before the report; the whole reply when there is no report.
    pub answer: String,
    pub done: Option<String>,
    pub went_wrong: Option<String>,
    pub learned: Vec<String>,
    pub decisions: Option<String>,
    pub left: Option<String>,
}

impl Report {
    /// The report of a call made with the report turned off: the reply is only an answer.
    pub(crate) fn off(reply: &str) -> Self {
        Self {
            state: ReportState::Off,
            answer: reply.trim().to_owned(),
            done: None,
            went_wrong: None,
            learned: Vec::new(),
            decisions: None,
            left: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Label {
    Done,
    WentWrong,
    Learned,
    Decisions,
    Left,
}

const LABELS: [(&str, Label); 6] = [
    ("done", Label::Done),
    ("went wrong", Label::WentWrong),
    ("learned", Label::Learned),
    ("decisions", Label::Decisions),
    ("decision", Label::Decisions),
    ("left", Label::Left),
];

enum Line<'a> {
    Blank,
    Heading,
    Label(Label, &'a str),
    Text(&'a str),
}

struct Run<'a> {
    start: usize,
    entries: Vec<(Label, Vec<&'a str>)>,
}

/// Reads the report out of a job's final reply (rules in the module docs).
pub(crate) fn parse_report(reply: &str) -> Report {
    let lines = classify(super::explain_reply::split_job_facts(reply).0);
    let mut last: Option<Run<'_>> = None;
    let mut current: Option<Run<'_>> = None;
    let mut gap = false;
    for (index, line) in lines.iter().enumerate() {
        match *line {
            Line::Label(label, rest) => {
                let run = current.get_or_insert_with(|| Run {
                    start: index,
                    entries: Vec::new(),
                });
                run.entries.push((label, vec![rest]));
                gap = false;
            }
            Line::Blank => gap = current.is_some(),
            Line::Heading => {
                if let Some(run) = current.take() {
                    last = Some(run);
                }
            }
            Line::Text(text) => {
                if gap {
                    if let Some(run) = current.take() {
                        last = Some(run);
                    }
                } else if let Some((_, body)) =
                    current.as_mut().and_then(|run| run.entries.last_mut())
                {
                    body.push(text);
                }
            }
        }
    }
    if let Some(run) = current {
        last = Some(run);
    }
    let Some(run) = last else {
        return missing(reply);
    };

    let mut report = Report {
        state: ReportState::Missing,
        answer: answer(reply, run.start),
        done: None,
        went_wrong: None,
        learned: Vec::new(),
        decisions: None,
        left: None,
    };
    for (label, body) in &run.entries {
        let cleaned: Vec<&str> = body
            .iter()
            .map(|line| strip_bullet(line.trim()).trim())
            .filter(|line| !line.is_empty())
            .collect();
        if cleaned.is_empty() {
            continue;
        }
        let field = match label {
            Label::Learned => {
                report
                    .learned
                    .extend(cleaned.iter().map(|line| (*line).to_owned()));
                continue;
            }
            Label::Done => &mut report.done,
            Label::WentWrong => &mut report.went_wrong,
            Label::Decisions => &mut report.decisions,
            Label::Left => &mut report.left,
        };
        let text = cleaned.join("\n");
        match field {
            Some(previous) => {
                previous.push('\n');
                previous.push_str(&text);
            }
            None => *field = Some(text),
        }
    }
    report.state = if report.done.is_some() && report.left.is_some() {
        ReportState::Full
    } else if report.done.is_some()
        || report.left.is_some()
        || report.went_wrong.is_some()
        || report.decisions.is_some()
        || !report.learned.is_empty()
    {
        ReportState::Partial
    } else {
        return missing(reply);
    };
    report
}

/// What the agent says is still undone, when its reply declares the work unfinished. `Left:` is
/// a note and never parks a job on its own (issue 258): most reports list small leftovers there
/// (docs, a check not run), and an empty `Done:` is no signal either. A reply counts as unfinished
/// only when a line starts with `Blocked:`, or when `Left:` says in words that the agent could not
/// finish the task. A reply without a recognizable shape counts as finished.
pub(crate) fn declared_unfinished(reply: &str) -> Option<String> {
    let report = parse_report(reply);
    if let Some(left) = report.left {
        let text = left.lines().collect::<Vec<_>>().join(" ");
        let lower = text.trim().to_lowercase();
        let lower = lower.trim_matches(|c: char| !c.is_alphanumeric());
        let none = ["nothing", "none", "n/a", "no"]
            .iter()
            .any(|word| lower == *word || lower.starts_with(&format!("{word} ")));
        let says_unfinished = !none
            && [
                "not finished",
                "unfinished",
                "incomplete",
                "not complete",
                "not done",
                "did not finish",
                "could not finish",
                "could not complete",
                "task was not",
            ]
            .iter()
            .any(|phrase| lower.contains(phrase));
        if says_unfinished {
            return Some(text);
        }
    }
    reply
        .lines()
        .map(|line| strip_bullet(line.trim()).trim())
        .find(|line| line.starts_with("Blocked:"))
        .map(str::to_owned)
}

fn missing(reply: &str) -> Report {
    Report {
        state: ReportState::Missing,
        ..Report::off(reply)
    }
}

/// The reply's lines, each classified; fenced lines are always text.
fn classify(reply: &str) -> Vec<Line<'_>> {
    let mut fence: Option<(char, usize)> = None;
    let mut out = Vec::new();
    for line in reply.lines() {
        let trimmed = line.trim();
        if let Some((marker, count)) = fence {
            let run = trimmed.chars().take_while(|c| *c == marker).count();
            if run >= count && trimmed.chars().all(|c| c == marker) {
                fence = None;
            }
            out.push(Line::Text(line));
            continue;
        }
        if let Some(open) = fence_open(trimmed) {
            fence = Some(open);
            out.push(Line::Text(line));
            continue;
        }
        out.push(if trimmed.is_empty() {
            Line::Blank
        } else if is_heading(trimmed) {
            Line::Heading
        } else if let Some((label, rest)) = label_at(trimmed) {
            Line::Label(label, rest)
        } else {
            Line::Text(line)
        });
    }
    out
}

fn fence_open(line: &str) -> Option<(char, usize)> {
    let marker = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let count = line.chars().take_while(|c| *c == marker).count();
    (count >= 3).then_some((marker, count))
}

fn is_heading(line: &str) -> bool {
    let rest = line.trim_start_matches('#');
    rest.len() < line.len()
        && line.len() - rest.len() <= 6
        && (rest.is_empty() || rest.starts_with(' '))
}

fn is_report_heading(line: &str) -> bool {
    is_heading_named(line, "report")
}

/// A heading whose text is `name`, in any case, with or without a closing `:`.
fn is_heading_named(line: &str, name: &str) -> bool {
    let line = line.trim();
    is_heading(line)
        && line
            .trim_start_matches('#')
            .trim()
            .trim_end_matches(':')
            .trim()
            .eq_ignore_ascii_case(name)
}

fn label_at(line: &str) -> Option<(Label, &str)> {
    let text = strip_bullet(line).trim_start_matches(['*', '_']);
    LABELS.iter().find_map(|(name, label)| {
        let head = text.get(..name.len())?;
        if !head.eq_ignore_ascii_case(name) {
            return None;
        }
        let rest = text[name.len()..]
            .trim_start_matches(['*', '_'])
            .strip_prefix(':')?;
        Some((*label, rest.trim_start_matches(['*', '_']).trim()))
    })
}

fn strip_bullet(line: &str) -> &str {
    for bullet in ["- ", "* ", "+ "] {
        if let Some(rest) = line.strip_prefix(bullet) {
            return rest.trim_start();
        }
    }
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 {
        let rest = &line[digits..];
        if let Some(rest) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
            return rest.trim_start();
        }
    }
    line
}

/// The reply's lines before `start`, without trailing blank lines and a `## Report` heading.
fn answer(reply: &str, start: usize) -> String {
    let mut lines: Vec<&str> = reply.lines().take(start).collect();
    while lines
        .last()
        .is_some_and(|line| line.trim().is_empty() || is_report_heading(line))
    {
        lines.pop();
    }
    lines.join("\n").trim().to_owned()
}

/// The first sentence of the first non-empty line: up to `.`, `!` or `?` followed by a space
/// or the end, outside inline code.
fn first_sentence(text: &str) -> String {
    let line = text
        .lines()
        .map(|line| strip_bullet(line.trim()).trim())
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let mut code = false;
    let mut chars = line.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        match c {
            '`' => code = !code,
            '.' | '!' | '?'
                if !code && chars.peek().is_none_or(|(_, next)| next.is_whitespace()) =>
            {
                return line[..at + c.len_utf8()].to_owned();
            }
            _ => {}
        }
    }
    line.to_owned()
}

fn clip(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max - 1).collect();
    out.push('…');
    out
}

/// The session note's one-line summary: what the job says it did, else what it was asked.
pub(crate) fn summary(report: &Report, task: &str) -> String {
    let done = report.done.as_deref();
    let text = match done.or_else(|| stray_done(&report.answer)) {
        Some(done) => first_sentence(done),
        None => format!("Asked: {}", first_sentence(task)),
    };
    clip(text.trim(), SUMMARY_CHARS)
}

/// Why a job failed, in one line: the first line of `error` after the recovery steps of a kept
/// checkout and the list of files left, which say nothing about the cause.
fn error_cause(error: &str) -> Option<&str> {
    let mut text = error.trim();
    while let Some(start) = text.find(RETAINED) {
        let block = &text[start..];
        // The recovery steps end in one of these, then `: ` and what they wrap.
        let after = ["`.: ", " has landed.: "]
            .iter()
            .filter_map(|mark| block.find(mark).map(|at| at + mark.len()))
            .min();
        match after {
            Some(after) => text = &block[after..],
            None => {
                text = text[..start].trim_end_matches([':', ' ']);
                break;
            }
        }
    }
    if text.starts_with(LEFT_FILES)
        && let Some((_, after)) = text.split_once(": ")
        && let Some((_, after)) = after.split_once(": ")
    {
        text = after;
    }
    text.lines().map(str::trim).find(|line| !line.is_empty())
}

/// The summary of a session note: [`summary`], led by the cause when the job failed, so day and
/// agent pages say why.
fn note_summary(job: &JobNote<'_>, report: &Report) -> String {
    let text = summary(report, job.task);
    let cause = (job.status == "failed")
        .then(|| job.error.or(job.violation).and_then(error_cause))
        .flatten();
    match cause {
        Some(cause) => {
            let cause = clip(cause.trim_end_matches('.'), CAUSE_CHARS);
            clip(&format!("Error: {cause}. {text}"), SUMMARY_CHARS)
        }
        None => text,
    }
}

/// The first line of the last `Done:` label or `## Done` section in text that is not the parsed
/// report: a report split by a list or a paragraph, written with headings, or sent with the
/// report turned off.
fn stray_done(text: &str) -> Option<&str> {
    let mut found = None;
    let mut open = false;
    for (line, raw) in classify(text).into_iter().zip(text.lines()) {
        match line {
            Line::Label(Label::Done, rest) => {
                open = rest.is_empty();
                if !open {
                    found = Some(rest);
                }
            }
            Line::Heading => open = is_heading_named(raw, "done"),
            Line::Text(text) if open => {
                if fence_open(text.trim()).is_none() {
                    found = Some(text);
                }
                open = false;
            }
            Line::Label(..) => open = false,
            Line::Text(_) | Line::Blank => {}
        }
    }
    found
}

/// The note path of job `id` first recorded on `date`, inside the vault.
pub(crate) fn session_path(id: &str, date: &str) -> String {
    format!(
        "{}/{}.md",
        schema::session_folder(date),
        schema::title_for(Kind::Session, &Source::Job { id, date })
    )
}

/// The day page of `date`, inside the vault.
pub(crate) fn day_path(date: &str) -> String {
    format!(
        "{}/{}.md",
        Kind::Day.folder(),
        schema::title_for(Kind::Day, &Source::Day(date))
    )
}

/// The agent page of `account`, inside the vault.
pub(crate) fn agent_path(account: &str) -> String {
    format!(
        "{}/{}.md",
        Kind::Agent.folder(),
        schema::title_for(Kind::Agent, &Source::Name(account))
    )
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn cell(text: &str) -> String {
    clip(&one_line(text), 200).replace('|', "\\|")
}

/// `text` as a quote block of at most `max` lines; a note says where the rest is.
fn quote(text: &str, max: usize, raw: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = String::new();
    for line in lines.iter().take(max) {
        if line.trim().is_empty() {
            out.push_str(">\n");
        } else {
            let _ = writeln!(out, "> {line}");
        }
    }
    if lines.len() > max {
        let _ = writeln!(out, "\n{} more lines in {raw}.", lines.len() - max);
    }
    out
}

fn tokens_text(tokens: Option<(u64, u64)>) -> Option<String> {
    tokens.map(|(input, output)| format!("{input} in, {output} out"))
}

/// The attempt rows of an existing note, by attempt number.
fn attempt_rows(previous: Option<&str>) -> BTreeMap<u32, String> {
    let mut rows = BTreeMap::new();
    let Some(region) = previous.and_then(|text| get_region(text, "attempts")) else {
        return rows;
    };
    for line in region.lines() {
        let Some(number) = line
            .strip_prefix('|')
            .and_then(|rest| rest.split('|').next())
            .and_then(|first| first.trim().parse::<u32>().ok())
        else {
            continue;
        };
        rows.insert(number, line.to_owned());
    }
    rows
}

fn attempt_row(job: &JobNote<'_>, report: &Report) -> String {
    let error = job
        .error
        .or(job.violation)
        .and_then(|error| error.lines().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or_default();
    format!(
        "| {} | {} | {} | {} | {} | {} |",
        job.attempt.max(1),
        job.finished.format("%Y-%m-%d %H:%M"),
        cell(job.status),
        cell(error),
        tokens_text(job.tokens).unwrap_or_default(),
        cell(report.went_wrong.as_deref().unwrap_or_default()),
    )
}

fn push_detail(out: &mut String, label: &str, text: Option<&str>) {
    let Some(text) = text.map(str::trim).filter(|text| !text.is_empty()) else {
        return;
    };
    let mut lines = text.lines();
    let _ = writeln!(
        out,
        "- {label}: {}",
        lines.next().unwrap_or_default().trim_end()
    );
    for line in lines {
        if line.trim().is_empty() {
            out.push('\n');
        } else {
            let _ = writeln!(out, "  {}", line.trim_end());
        }
    }
}

fn header(job: &JobNote<'_>, attempts: u32, raw: &str, links: &Repair) -> String {
    let mut out = quote(job.task.trim(), usize::MAX, raw);
    out.push('\n');
    let account = schema::title_for(Kind::Agent, &Source::Name(job.account));
    let mut who = format!("- Agent: [[{account}]]");
    if job.agent != job.account {
        let _ = write!(who, " ({})", job.agent);
    }
    for (name, value) in [
        ("model", job.model.map(str::to_owned)),
        ("effort", job.effort.map(str::to_owned)),
        ("role", job.role.map(str::to_owned)),
        ("chair", job.chair.map(|chair| chair.to_string())),
    ] {
        if let Some(value) = value {
            let _ = write!(who, ", {name} {value}");
        }
    }
    out.push_str(&who);
    out.push('\n');
    if let Some(run) = job.parent_session {
        let _ = writeln!(out, "- Leader run: `{run}`");
    }
    if let Some(plan) = job.plan {
        match job.plan_task {
            Some(task) => {
                let _ = writeln!(out, "- Plan: `{plan}`, task {task}");
            }
            None => {
                let _ = writeln!(out, "- Plan: `{plan}`");
            }
        }
    }
    let mut outcome = format!("- Outcome: {}", job.status);
    if attempts > 1 {
        let _ = write!(outcome, " (attempt {} of {attempts})", job.attempt.max(1));
    }
    let _ = write!(outcome, ", {} s", job.seconds);
    if let Some(tokens) = tokens_text(job.tokens) {
        let _ = write!(outcome, ", tokens {tokens}");
    }
    out.push_str(&outcome);
    out.push('\n');
    if let Some(conversation) = job.conversation {
        let _ = writeln!(out, "- Conversation: {conversation}");
    }
    if let Some(commit) = job.merge_commit {
        let _ = writeln!(out, "- Merge commit: `{commit}`");
    }
    push_detail(&mut out, "Merge", job.merge);
    push_detail(&mut out, "Error", job.error);
    push_detail(&mut out, "Violation", job.violation);
    push_detail(&mut out, "Workspace warning", job.workspace_warning);
    if !job.changes.is_empty() {
        let files: Vec<&str> = job.changes.iter().map(|change| change.path()).collect();
        let _ = writeln!(out, "- Changed: {}", files.join(", "));
        // On a line of its own: maps read the paths of the line above as plain text.
        let pages: Vec<String> = files.iter().filter_map(|file| links.page(file)).collect();
        if !pages.is_empty() {
            let _ = writeln!(out, "- Wiki pages: {}", pages.join(", "));
        }
    }
    let _ = writeln!(out, "- Raw output: {raw}");
    out
}

fn raw_link(id: &str) -> String {
    // sessions/YYYY-MM/ sits two folders below the vault, which sits in the room.
    format!("[jobs/{id}.md](../../../jobs/{id}.md)")
}

/// The region of a session note that lists the note the job's landing filed and the vault
/// changes that were not applied.
const FILED: &str = "filed";

/// The `Notes: [[note]]` line of a session note's *Filed notes* region, when landing filed a
/// draft for the job. A retry that records the job again keeps it, so the draft is filed once.
pub(crate) fn filed_link(text: &str) -> Option<&str> {
    get_region(text, FILED)?
        .lines()
        .find(|line| line.starts_with("Notes: [["))
}

/// Writes `body` in the *Filed notes* section of a session note, adding the section at the end
/// when the note has none.
pub(crate) fn set_filed(text: &str, body: &str) -> String {
    if get_region(text, FILED).is_some() {
        return set_region(text, FILED, body);
    }
    let mut out = text.trim_end().to_owned();
    let _ = write!(out, "\n\n## Filed notes\n{}", region_block(FILED));
    set_region(&out, FILED, body)
}

fn region_block(name: &str) -> String {
    format!(
        "{}\n{}\n",
        super::generated::begin_marker(name),
        super::generated::end_marker(name)
    )
}

/// The session note of `job`, first recorded on `date`. `previous` is the note as it stands,
/// whose earlier attempt rows are kept. `links` leaves no link in it that opens nothing.
pub(super) fn render_session(
    job: &JobNote<'_>,
    report: &Report,
    date: &str,
    previous: Option<&str>,
    links: &Repair,
) -> String {
    let mut rows = attempt_rows(previous);
    rows.insert(job.attempt.max(1), attempt_row(job, report));
    let attempts = rows.keys().copied().max().unwrap_or(1);
    let summary = note_summary(job, report);
    let raw = raw_link(job.id);

    let mut front = Frontmatter::default();
    let seconds = job.seconds.to_string();
    let attempts_text = attempts.to_string();
    let tokens_in = job.tokens.map(|(input, _)| input.to_string());
    let tokens_out = job.tokens.map(|(_, output)| output.to_string());
    let started = job.started.to_rfc3339();
    let created = previous
        .map(Note::parse)
        .and_then(|note| note.created().map(str::to_owned))
        .unwrap_or_else(|| date.to_owned());
    for key in COMMON_PROPERTIES {
        let value = match key {
            "type" => Value::Text(Kind::Session.name().into()),
            "summary" => Value::Text(summary.clone()),
            "aliases" => Value::List(Vec::new()),
            "writer" => Value::Text(CODE_WRITER.into()),
            "authors" => Value::List(vec![job.account.to_owned()]),
            "created" => Value::Text(created.clone()),
            "checked" => Value::Text(job.checked.unwrap_or_default().into()),
            _ => continue,
        };
        front.set(key, value);
    }
    for property in Kind::Session.properties() {
        let value = match property.name {
            "job" => Some(job.id),
            "agent" => Some(job.agent),
            "account" => Some(job.account),
            "model" => job.model,
            "effort" => job.effort,
            "role" => job.role,
            "outcome" => Some(job.status),
            "attempts" => Some(attempts_text.as_str()),
            "seconds" => Some(seconds.as_str()),
            "tokens_in" => tokens_in.as_deref(),
            "tokens_out" => tokens_out.as_deref(),
            "plan" => job.plan,
            "merge_commit" => job.merge_commit,
            "started" => Some(started.as_str()),
            "parent_session" => job.parent_session,
            "report" => Some(report.state.name()),
            _ => None,
        };
        match value {
            Some(value) => front.set(property.name, Value::Text(value.into())),
            None if property.required => front.set(property.name, Value::Text(String::new())),
            None => {}
        }
    }

    let mut body = format!(
        "{summary}\n\n## Header\n{}\n## Attempts\n{}",
        region_block("header"),
        region_block("attempts")
    );
    for (name, text) in [
        ("Done", report.done.clone()),
        ("Went wrong", report.went_wrong.clone()),
        (
            "Learned",
            (!report.learned.is_empty()).then(|| {
                report
                    .learned
                    .iter()
                    .map(|item| format!("- {item}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            }),
        ),
        ("Decisions", report.decisions.clone()),
        ("Left", report.left.clone()),
    ] {
        if let Some(text) = text {
            let _ = write!(body, "\n## {name}\n{text}\n");
        }
    }
    let show_reply = !report.answer.is_empty() && report.state != ReportState::Missing;
    if show_reply {
        let _ = write!(body, "\n## Reply\n{}", region_block("reply"));
    }
    let show_raw = report.state == ReportState::Missing && !report.answer.is_empty();
    if show_raw {
        let _ = write!(body, "\n## Raw reply\n{}", region_block("raw-reply"));
    }
    let mut text = Note {
        frontmatter: Some(front),
        body,
    }
    .render();
    text = set_region(&text, "header", &header(job, attempts, &raw, links));
    let table = rows.values().cloned().collect::<Vec<_>>().join("\n");
    text = set_region(&text, "attempts", &format!("{ATTEMPTS_HEAD}\n{table}"));
    if show_reply {
        text = set_region(&text, "reply", &quote(&report.answer, REPLY_LINES, &raw));
    }
    if show_raw {
        text = set_region(
            &text,
            "raw-reply",
            &quote(&report.answer, RAW_REPLY_LINES, &raw),
        );
    }
    if let Some(link) = previous.and_then(filed_link) {
        text = set_filed(&text, link);
    }
    links.text(&text).0
}

/// What a day or agent page shows of one session note.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SessionRow {
    pub title: String,
    pub date: String,
    pub account: String,
    pub outcome: String,
    pub summary: String,
    pub started: String,
    /// A leader session note (`Session N (date)`), listed on day pages only.
    pub leader: bool,
}

impl SessionRow {
    fn time(&self) -> &str {
        self.started.get(11..16).unwrap_or_default()
    }

    fn tail(&self) -> String {
        let mut text = self.outcome.clone();
        if !self.summary.is_empty() {
            text.push_str(". ");
            text.push_str(&self.summary);
        }
        text
    }
}

/// The session notes under `sessions/` (`sessions/<month>/` when given): job sessions and
/// leader sessions, oldest first.
pub(crate) fn session_rows(root: &Path, month: Option<&str>) -> Vec<SessionRow> {
    let notes = match month {
        Some(month) => session_notes(root)
            .into_iter()
            .filter(|(title, _)| {
                title
                    .rsplit_once(" (")
                    .is_some_and(|(_, date)| date.starts_with(month))
            })
            .collect(),
        None => session_notes(root),
    };
    let mut rows = Vec::new();
    for (title, note) in notes {
        let leader = is_leader_note(&note);
        if !leader && note.field("job").is_none() {
            continue;
        }
        let date = title
            .rsplit_once(" (")
            .and_then(|(_, date)| date.strip_suffix(')'))
            .or(note.created())
            .unwrap_or_default()
            .to_owned();
        let (account, outcome) = if leader {
            (note.field("leader"), Some("leader session"))
        } else {
            (note.field("account"), note.field("outcome"))
        };
        rows.push(SessionRow {
            date,
            account: account.unwrap_or_default().to_owned(),
            outcome: outcome.unwrap_or_default().to_owned(),
            summary: note.summary().unwrap_or_default().to_owned(),
            started: note.field("started").unwrap_or_default().to_owned(),
            leader,
            title,
        });
    }
    rows.sort_by(|a, b| a.started.cmp(&b.started).then(a.title.cmp(&b.title)));
    rows
}

/// The page as it stands, or a new skeleton; `None` when someone else owns the page.
fn page_base(previous: Option<&str>, skeleton: impl FnOnce() -> String) -> Option<String> {
    match previous {
        Some(text) if Note::parse(text).writer() == Some(CODE_WRITER) => Some(text.to_owned()),
        Some(_) => None,
        None => Some(skeleton()),
    }
}

fn page(front: &[(&str, Value)], body: String) -> String {
    let mut frontmatter = Frontmatter::default();
    for (key, value) in front {
        frontmatter.set(key, value.clone());
    }
    Note {
        frontmatter: Some(frontmatter),
        body,
    }
    .render()
}

/// The day page of `date` listing `rows` of that day, oldest first.
pub(crate) fn render_day(
    date: &str,
    rows: &[SessionRow],
    previous: Option<&str>,
) -> Option<String> {
    let text = page_base(previous, || {
        let summary = format!("Sessions of {date}.");
        page(
            &[
                ("type", Value::Text(Kind::Day.name().into())),
                ("summary", Value::Text(summary.clone())),
                ("writer", Value::Text(CODE_WRITER.into())),
                ("created", Value::Text(date.into())),
            ],
            format!("{summary}\n\n## Sessions\n{}", region_block("sessions")),
        )
    })?;
    let lines: Vec<String> = rows
        .iter()
        .filter(|row| row.date == date)
        .map(|row| {
            format!(
                "- {} [[{}]] {}: {}",
                row.time(),
                row.title,
                row.account,
                row.tail()
            )
        })
        .collect();
    Some(set_region(&text, "sessions", &lines.join("\n")))
}

/// The agent page of the job's account, listing its newest [`AGENT_JOBS`] sessions.
pub(crate) fn render_agent(
    job: &JobNote<'_>,
    date: &str,
    rows: &[SessionRow],
    previous: Option<&str>,
) -> Option<String> {
    let text = page_base(previous, || {
        let summary = clip(&format!("Agent account {}.", job.account), SUMMARY_CHARS);
        let mut front = vec![
            ("type", Value::Text(Kind::Agent.name().into())),
            ("summary", Value::Text(summary.clone())),
            ("writer", Value::Text(CODE_WRITER.into())),
            ("created", Value::Text(date.into())),
            ("status", Value::Text("active".into())),
            ("adapter", Value::Text(job.agent.into())),
            ("account", Value::Text(job.account.into())),
        ];
        if let Some(model) = job.model {
            front.push(("model", Value::Text(model.into())));
        }
        page(
            &front,
            format!("{summary}\n\n## Jobs\n{}", region_block("jobs")),
        )
    })?;
    let mine: Vec<&SessionRow> = rows
        .iter()
        .rev()
        .filter(|row| !row.leader && row.account == job.account)
        .collect();
    let mut lines: Vec<String> = mine
        .iter()
        .take(AGENT_JOBS)
        .map(|row| {
            format!(
                "- {} {} [[{}]]: {}",
                row.date,
                row.time(),
                row.title,
                row.tail()
            )
        })
        .collect();
    if mine.len() > AGENT_JOBS {
        lines.push(format!("- and {} more", mine.len() - AGENT_JOBS));
    }
    Some(set_region(&text, "jobs", &lines.join("\n")))
}

/// What a leader session note writes when it has neither the leader's sections nor jobs.
pub const NO_SUMMARY: &str = "The leader wrote no summary.";
/// How far back a leader without a run id and without a previous note looks for jobs.
const FALLBACK_HOURS: i64 = 24;

/// A job as a leader session note lists it (read from `jobs/<id>.json`).
#[derive(Clone, Debug)]
pub struct LeaderJob {
    pub id: String,
    pub account: String,
    pub status: String,
    pub started: DateTime<Utc>,
    /// The leader run that dispatched it (`ROOMIA_LEADER_RUN`), if any.
    pub parent_session: Option<String>,
}

/// The leader's six sections of a session note. A `None` or blank section is left out.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LeaderSections {
    pub asked: Option<String>,
    pub done: Option<String>,
    pub went_wrong: Option<String>,
    pub learned: Option<String>,
    pub decisions: Option<String>,
    pub left: Option<String>,
}

impl LeaderSections {
    /// The sections with text, by heading, in the order of [`schema::LEADER_SESSION_SECTIONS`].
    fn present(&self) -> Vec<(&'static str, &str)> {
        [
            ("What the person asked", &self.asked),
            ("What was done and why", &self.done),
            ("What went wrong", &self.went_wrong),
            ("What was learned", &self.learned),
            ("Decisions", &self.decisions),
            ("Left pending", &self.left),
        ]
        .into_iter()
        .filter_map(|(name, text)| {
            let text = text.as_deref()?.trim();
            (!text.is_empty()).then_some((name, text))
        })
        .collect()
    }

    pub fn is_empty(&self) -> bool {
        self.present().is_empty()
    }
}

/// What `roomia session note` asks to write.
#[derive(Clone, Debug)]
pub struct LeaderNote<'a> {
    /// The account that leads.
    pub leader: &'a str,
    /// The leader run (`ROOMIA_LEADER_RUN`); `None` for a leader with no run id, which gets the
    /// time window since the previous note, limited to jobs with no `parent_session`.
    pub run: Option<&'a str>,
    /// When the run started, if known.
    pub started: Option<DateTime<Utc>>,
    pub sections: LeaderSections,
}

/// A leader session note already in the vault.
#[derive(Clone, Debug)]
struct LeaderRecord {
    number: u32,
    run: String,
    ended: Option<DateTime<Utc>>,
    jobs: Vec<String>,
}

/// The `sessions/<month>/` notes with `type: session`, with their titles.
fn session_notes(root: &Path) -> Vec<(String, Note)> {
    let base = root.join(Kind::Session.folder());
    let Ok(months) = fs::read_dir(&base) else {
        return Vec::new();
    };
    let mut notes = Vec::new();
    for folder in months.flatten().map(|entry| entry.path()) {
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
                continue;
            }
            let (Some(title), Ok(text)) = (
                path.file_stem().and_then(|stem| stem.to_str()),
                fs::read_to_string(&path),
            ) else {
                continue;
            };
            let note = Note::parse(&text);
            if note.kind() == Some(Kind::Session) {
                notes.push((title.to_owned(), note));
            }
        }
    }
    notes
}

fn is_leader_note(note: &Note) -> bool {
    note.field("job").is_none() && note.field("number").is_some()
}

fn leader_records(root: &Path) -> Vec<LeaderRecord> {
    session_notes(root)
        .into_iter()
        .filter(|(_, note)| is_leader_note(note))
        .map(|(_, note)| LeaderRecord {
            number: note
                .field("number")
                .and_then(|n| n.parse().ok())
                .unwrap_or(0),
            run: note.field("run").unwrap_or_default().to_owned(),
            ended: note
                .field("ended")
                .and_then(|time| DateTime::parse_from_rfc3339(time).ok())
                .map(|time| time.with_timezone(&Utc)),
            jobs: note.list("jobs").into_iter().map(str::to_owned).collect(),
        })
        .collect()
}

/// The jobs a new note of `run` lists, oldest first. With a run: its jobs that no earlier note
/// listed. Without: jobs with no `parent_session`, not listed yet, started after the previous
/// leader note (else after `since`, else in the last [`FALLBACK_HOURS`]).
fn jobs_for<'a>(
    run: Option<&str>,
    jobs: &'a [LeaderJob],
    records: &[LeaderRecord],
    since: Option<DateTime<Utc>>,
    now: DateTime<Utc>,
) -> Vec<&'a LeaderJob> {
    let listed: BTreeSet<&str> = records
        .iter()
        .flat_map(|record| record.jobs.iter().map(String::as_str))
        .collect();
    let window = records
        .iter()
        .filter_map(|record| record.ended)
        .max()
        .or(since)
        .unwrap_or(now - chrono::Duration::hours(FALLBACK_HOURS));
    let mut out: Vec<&LeaderJob> = jobs
        .iter()
        .filter(|job| !listed.contains(job.id.as_str()))
        .filter(|job| match run {
            Some(run) => job.parent_session.as_deref() == Some(run),
            None => job.parent_session.is_none() && job.started > window,
        })
        .collect();
    out.sort_by(|a, b| a.started.cmp(&b.started).then(a.id.cmp(&b.id)));
    out
}

/// One line of *Jobs in this session*: a link to the job's session note when it has one.
fn job_line(job: &LeaderJob, rows: &[SessionRow]) -> String {
    let prefix = format!("Job {} (", job.id);
    match rows.iter().find(|row| row.title.starts_with(&prefix)) {
        Some(row) => format!("- [[{}]] {}: {}", row.title, job.account, row.tail()),
        None => format!("- Job `{}` {}: {}", job.id, job.account, job.status),
    }
}

struct LeaderRender<'a> {
    number: u32,
    date: &'a str,
    leader: &'a str,
    run: &'a str,
    started: &'a str,
    ended: &'a str,
    writer: &'a str,
    sections: &'a LeaderSections,
    jobs: &'a [&'a LeaderJob],
    rows: &'a [SessionRow],
}

/// What a note without the leader's sections says about its jobs, such as
/// `No leader summary. 3 jobs: 2 failed, 1 merged.`
fn job_counts(jobs: &[&LeaderJob]) -> Option<String> {
    let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
    for job in jobs {
        *counts.entry(job.status.as_str()).or_default() += 1;
    }
    let counts: Vec<String> = counts
        .iter()
        .map(|(status, count)| format!("{count} {status}"))
        .collect();
    let noun = if jobs.len() == 1 { "job" } else { "jobs" };
    (!jobs.is_empty()).then(|| {
        format!(
            "No leader summary. {} {noun}: {}.",
            jobs.len(),
            counts.join(", ")
        )
    })
}

fn leader_summary(sections: &LeaderSections, jobs: &[&LeaderJob]) -> String {
    let text = match (&sections.done, &sections.asked) {
        (Some(done), _) if !done.trim().is_empty() => first_sentence(done),
        (_, Some(asked)) if !asked.trim().is_empty() => format!("Asked: {}", first_sentence(asked)),
        _ => sections.present().first().map_or_else(
            || job_counts(jobs).unwrap_or_else(|| NO_SUMMARY.to_owned()),
            |(_, text)| first_sentence(text),
        ),
    };
    clip(text.trim(), SUMMARY_CHARS)
}

fn render_leader(note: &LeaderRender<'_>) -> String {
    let summary = leader_summary(note.sections, note.jobs);
    let mut front = Frontmatter::default();
    for (key, value) in [
        ("type", Value::Text(Kind::Session.name().into())),
        ("summary", Value::Text(summary.clone())),
        ("aliases", Value::List(Vec::new())),
        ("writer", Value::Text(note.writer.into())),
        ("authors", Value::List(vec![note.leader.to_owned()])),
        ("created", Value::Text(note.date.into())),
        ("number", Value::Text(note.number.to_string())),
        ("leader", Value::Text(note.leader.into())),
        ("run", Value::Text(note.run.into())),
        ("started", Value::Text(note.started.into())),
        ("ended", Value::Text(note.ended.into())),
        (
            "jobs",
            Value::List(note.jobs.iter().map(|job| job.id.clone()).collect()),
        ),
    ] {
        front.set(key, value);
    }
    let mut body = format!("{summary}\n");
    let present = note.sections.present();
    // With jobs, the summary above already says that the leader's sections are missing.
    if present.is_empty() && note.jobs.is_empty() {
        let _ = write!(body, "\n{NO_SUMMARY}\n");
    }
    for (name, text) in present {
        let _ = write!(body, "\n## {name}\n{text}\n");
    }
    let _ = write!(body, "\n## Jobs in this session\n{}", region_block("jobs"));
    let text = Note {
        frontmatter: Some(front),
        body,
    }
    .render();
    let lines: Vec<String> = if note.jobs.is_empty() {
        vec!["No jobs.".to_owned()]
    } else {
        note.jobs
            .iter()
            .map(|job| job_line(job, note.rows))
            .collect()
    };
    set_region(&text, "jobs", &lines.join("\n"))
}

impl Vault {
    /// `roomia session note`: writes the next leader session note (`Session N (date)`) with the
    /// leader's sections and the jobs of this session, refreshes the day page and commits.
    /// Returns the note's path inside the vault.
    pub fn leader_note(&self, note: &LeaderNote<'_>) -> Result<String> {
        self.leader_note_at(note, Local::now().fixed_offset())
    }

    /// On `roomia lead` exit: when run `run` wrote no note, or dispatched jobs after its last
    /// one, writes a skeleton note (jobs and their counts) so the bulletin has no holes.
    /// Returns its path, or `None` when nothing was missing.
    pub fn leader_exit(
        &self,
        leader: &str,
        run: &str,
        started: Option<DateTime<Utc>>,
    ) -> Result<Option<String>> {
        self.leader_exit_at(leader, run, started, Local::now().fixed_offset())
    }

    pub(crate) fn leader_exit_at(
        &self,
        leader: &str,
        run: &str,
        started: Option<DateTime<Utc>>,
        now: DateTime<FixedOffset>,
    ) -> Result<Option<String>> {
        let records = leader_records(&self.root);
        if records.iter().any(|record| record.run == run) {
            let jobs = self.room_jobs()?;
            if jobs_for(Some(run), &jobs, &records, started, now.to_utc()).is_empty() {
                return Ok(None);
            }
        }
        let note = LeaderNote {
            leader,
            run: Some(run),
            started,
            sections: LeaderSections::default(),
        };
        self.leader_note_at(&note, now).map(Some)
    }

    fn room_jobs(&self) -> Result<Vec<LeaderJob>> {
        let room = self.root.parent().context("the vault has no room")?;
        crate::jobs::Jobs::leader_jobs(room)
    }

    pub(crate) fn leader_note_at(
        &self,
        note: &LeaderNote<'_>,
        now: DateTime<FixedOffset>,
    ) -> Result<String> {
        ensure!(!note.leader.trim().is_empty(), "the leader is empty");
        let run = note.run.map(str::trim).filter(|run| !run.is_empty());
        let _lock = self.lock()?;
        self.audit_locked(None, None)?;
        let records = leader_records(&self.root);
        let jobs = self.room_jobs()?;
        let listed = jobs_for(run, &jobs, &records, note.started, now.to_utc());

        let previous_end = records
            .iter()
            .filter(|record| record.run == run.unwrap_or_default())
            .filter_map(|record| record.ended)
            .max();
        let started = previous_end
            .or(note.started)
            .or_else(|| listed.first().map(|job| job.started))
            .unwrap_or_else(|| now.to_utc())
            .with_timezone(now.offset());

        let mut index = self.load_index();
        let number = records
            .iter()
            .map(|record| record.number)
            .chain([index.leader_sessions])
            .max()
            .unwrap_or(0)
            + 1;
        let date = now.format("%Y-%m-%d").to_string();
        let path = format!(
            "{}/{}.md",
            schema::session_folder(&date),
            schema::title_for(
                Kind::Session,
                &Source::Leader {
                    number,
                    date: &date
                }
            )
        );
        let file = self.root.join(&path);
        ensure!(!file.exists(), "{path} already exists");
        fs::create_dir_all(file.parent().context("missing session directory")?)?;
        let writer = if note.sections.is_empty() {
            CODE_WRITER
        } else {
            note.leader
        };
        let rows = session_rows(&self.root, None);
        let text = render_leader(&LeaderRender {
            number,
            date: &date,
            leader: note.leader,
            run: run.unwrap_or_default(),
            started: &started.to_rfc3339(),
            ended: &now.to_rfc3339(),
            writer,
            sections: &note.sections,
            jobs: &listed,
            rows: &rows,
        });
        atomic_write(&file, super::coverage::redact_secrets(&text).as_bytes())?;
        index.leader_sessions = number;
        self.save_index(&index)?;

        let day = day_path(&date);
        let day_file = self.root.join(&day);
        let mut paths = vec![path.clone()];
        let previous_day = fs::read_to_string(&day_file).ok();
        if let Some(text) = render_day(
            &date,
            &session_rows(&self.root, None),
            previous_day.as_deref(),
        ) {
            fs::create_dir_all(day_file.parent().context("missing bulletin directory")?)?;
            atomic_write(&day_file, text.as_bytes())?;
            paths.push(day);
        }
        self.commit_paths(
            writer,
            &format!("Leader session {number}"),
            &paths.iter().map(String::as_str).collect::<Vec<_>>(),
        )?;
        Ok(path)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn declared_unfinished_reads_left_and_blocked_lines() {
        use super::declared_unfinished as unfinished;
        assert_eq!(unfinished("Done: all of it.\nLeft: nothing"), None);
        assert_eq!(
            unfinished("Done: fixed.\nLeft: docs\n@@claim Reject unfinished jobs.\n@@quote x 1-2"),
            None
        );
        assert_eq!(unfinished("Done: x.\nLeft: None."), None);
        assert_eq!(unfinished("Fixed the parser, tests pass."), None);
        // Ordinary leftovers do not make a job unfinished.
        assert_eq!(
            unfinished("Done: the parser.\nLeft: docs are not updated"),
            None
        );
        assert_eq!(
            unfinished("Done: the fix.\nLeft: the clippy run is unverified"),
            None
        );
        // Words that say the task itself is not finished do.
        assert_eq!(
            unfinished("Done: half.\nLeft: the task is not finished, the retry path is missing"),
            Some("the task is not finished, the retry path is missing".into())
        );
        // "Left:" is a note: with nothing under "Done:" it does not park either (issue 258).
        assert_eq!(unfinished("Done: nothing.\nLeft: the whole change"), None);
        assert_eq!(unfinished("Done: the fix.\nLeft: follow-up for docs"), None);
        // "Could not" inside a report is not a signal on its own.
        assert_eq!(
            unfinished("Done: the fix.\nWent wrong: could not run the suite.\nLeft: nothing"),
            None
        );
        assert_eq!(
            unfinished("Blocked: the API key is missing\nDone: nothing"),
            Some("Blocked: the API key is missing".into())
        );
    }

    use std::path::Path;

    use anyhow::Result;
    use chrono::{DateTime, FixedOffset};
    use serde_json::{Value as Json, json};

    use super::*;
    use crate::vault::Vault;

    fn report_json(report: &Report) -> Json {
        json!({
            "report": report.state.name(),
            "done": report.done,
            "learned": report.learned,
            "left": report.left,
        })
    }

    #[test]
    fn every_reply_fixture_parses_to_its_expected_report() -> Result<()> {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/vault/fixtures/reports");
        let mut names = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            let Some(name) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".expected.json"))
            else {
                continue;
            };
            names.push(name.to_owned());
        }
        names.sort();
        assert_eq!(names.len(), 14, "{names:?}");
        for name in &names {
            let reply = fs::read_to_string(dir.join(format!("{name}.md")))?;
            let expected: Json = serde_json::from_str(&fs::read_to_string(
                dir.join(format!("{name}.expected.json")),
            )?)?;
            assert_eq!(
                report_json(&parse_report(&reply)),
                expected,
                "fixture {name}"
            );
        }
        Ok(())
    }

    #[test]
    fn the_answer_and_other_labels_are_kept() {
        let reply = "Yes, it scans user/.\n\n## Report\n**Done**: Checked it.\n\
                     - Went wrong: Nothing\n  ran twice\nDecisions: kept A\n\n\
                     Learned:\n- a: one\n- b: two\nLeft: nothing\n\nThanks!";
        let report = parse_report(reply);
        assert_eq!(report.state, ReportState::Full);
        assert_eq!(report.answer, "Yes, it scans user/.");
        assert_eq!(report.done.as_deref(), Some("Checked it."));
        assert_eq!(report.went_wrong.as_deref(), Some("Nothing\nran twice"));
        assert_eq!(report.decisions.as_deref(), Some("kept A"));
        assert_eq!(report.learned, ["a: one", "b: two"]);
        assert_eq!(report.left.as_deref(), Some("nothing"));
        // The last run wins; labels inside a fence never start one.
        let later =
            parse_report("Done: old\n\nSome text.\n\n```\nDone: fenced\n```\nDone: new\nLeft: x");
        assert_eq!(later.done.as_deref(), Some("new"));
        assert!(later.answer.starts_with("Done: old"));
        assert!(label_at("Leftover: x").is_none());
        assert!(label_at("Done - x").is_none());
        assert_eq!(parse_report("Done:\nLeft:\n").state, ReportState::Missing);
    }

    #[test]
    fn summaries_take_the_first_sentence_of_done_or_the_task() {
        let report = parse_report("Done: Fixed `a.b` in x.rs. Then more.\nLeft: nothing");
        assert_eq!(summary(&report, "task"), "Fixed `a.b` in x.rs.");
        let missing = parse_report("I could not do it.");
        assert_eq!(
            summary(&missing, "Vault task: build it. Read the plan."),
            "Asked: Vault task: build it."
        );
        let long = "x".repeat(300);
        assert_eq!(summary(&missing, &long).chars().count(), SUMMARY_CHARS);
    }

    #[test]
    fn the_summary_takes_a_done_that_is_not_in_the_parsed_report() {
        for reply in [
            "Done: Fixed it.\n\nThe details follow.\n\nLeft: nothing",
            "## Done\n\n- Fixed it.\n",
            "Done:\n\nFixed it.\n",
        ] {
            let report = parse_report(reply);
            assert_eq!(summary(&report, "task"), "Fixed it.", "{reply}");
        }
        let off = Report::off("Done: Fixed it.");
        assert_eq!(summary(&off, "task"), "Fixed it.");
    }

    #[test]
    fn an_ended_conversation_adds_one_header_line() {
        let mut note = job("Done: Fixed.\nLeft: nothing", "done", None, 1);
        note.conversation = Some("3 of 8 round trips, ended: dismissed");
        let links = Repair::default();
        let report = Report::off(note.reply);
        let text = render_session(&note, &report, "2026-12-07", None, &links);
        assert!(
            text.contains("- Conversation: 3 of 8 round trips, ended: dismissed\n"),
            "{text}"
        );
        note.conversation = None;
        let text = render_session(&note, &report, "2026-12-07", None, &links);
        assert!(!text.contains("- Conversation:"), "{text}");
    }

    #[test]
    fn a_session_note_links_no_missing_note() {
        let note = job("See [[full/path]].", "done", None, 1);
        let report = Report::off(note.reply);
        let text = render_session(&note, &report, "2026-12-07", None, &Repair::default());
        assert!(text.contains("See `full/path`."), "{text}");
        assert!(!text.contains("[["), "{text}");
    }

    fn time(text: &str) -> DateTime<FixedOffset> {
        DateTime::parse_from_rfc3339(text).expect("time")
    }

    fn job<'a>(
        reply: &'a str,
        status: &'a str,
        error: Option<&'a str>,
        attempt: u32,
    ) -> JobNote<'a> {
        JobNote {
            id: "ab12c",
            agent: "claude",
            account: "claude2",
            model: Some("opus"),
            effort: Some("high"),
            role: Some("junior"),
            status,
            seconds: 42,
            plan: None,
            merge_commit: (status == "merged").then_some("abc1234"),
            at: time("2026-12-07T10:00:00+01:00"),
            reply,
            changes: &[],
            checked: None,
            ingest: false,
            task: "Fix the parser. Then test it.\nSecond line.",
            error,
            violation: None,
            workspace_warning: None,
            merge: None,
            chair: Some(2),
            parent_session: Some("run-1"),
            plan_task: None,
            tokens: Some((1200, 300)),
            attempt,
            started: time("2026-12-07T09:59:18+01:00"),
            finished: time(if attempt > 1 {
                "2026-12-07T11:30:00+01:00"
            } else {
                "2026-12-07T10:00:00+01:00"
            }),
            report: true,
            not_landed: false,
            conversation: None,
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        vault: Vault,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("temporary folder");
        let workspace = roomia_platform::fs::canonicalize(dir.path()).expect("canonical");
        let room = workspace.join(".roomia");
        fs::create_dir_all(&room).expect("room");
        let vault = Vault::init(&room, &workspace).expect("vault");
        Fixture { _dir: dir, vault }
    }

    fn read(vault: &Vault, rel: &str) -> String {
        fs::read_to_string(vault.root().join(rel)).unwrap_or_else(|_| panic!("missing {rel}"))
    }

    #[test]
    fn a_failed_job_is_recorded_with_its_error() -> Result<()> {
        let fx = fixture();
        let reply = "I'm sorry, `cargo test` failed with `ld: cannot find -lssl`.";
        let error = "agent exited with status 1\nld: cannot find -lssl";
        fx.vault.record_job(&job(reply, "failed", Some(error), 1))?;

        let note = read(&fx.vault, "sessions/2026-12/Job ab12c (2026-12-07).md");
        let parsed = Note::parse(&note);
        assert_eq!(parsed.note_type(), Some("session"));
        assert_eq!(parsed.writer(), Some("roomia"));
        assert_eq!(parsed.field("outcome"), Some("failed"));
        assert_eq!(parsed.field("report"), Some("missing"));
        assert_eq!(parsed.field("attempts"), Some("1"));
        assert_eq!(parsed.field("tokens_in"), Some("1200"));
        assert_eq!(parsed.field("parent_session"), Some("run-1"));
        let summary = "Error: agent exited with status 1. Asked: Fix the parser.";
        assert_eq!(parsed.summary(), Some(summary));
        let header = get_region(&note, "header").expect("header");
        assert!(
            header.contains("> Fix the parser. Then test it.\n> Second line."),
            "{header}"
        );
        assert!(header.contains("- Agent: [[claude2]] (claude), model opus, effort high"));
        assert!(header.contains("- Error: agent exited with status 1\n  ld: cannot find -lssl"));
        assert!(header.contains("[jobs/ab12c.md](../../../jobs/ab12c.md)"));
        let attempts = get_region(&note, "attempts").expect("attempts");
        assert!(
            attempts.contains("| 1 | 2026-12-07 10:00 | failed | agent exited with status 1 | 1200 in, 300 out |  |"),
            "{attempts}"
        );
        let raw = get_region(&note, "raw-reply").expect("raw reply");
        assert!(raw.contains("> I'm sorry"));
        assert!(!note.contains("## Done"));

        let day = read(&fx.vault, "bulletin/2026-12-07.md");
        let line = format!("- 09:59 [[Job ab12c (2026-12-07)]] claude2: failed. {summary}");
        assert!(day.contains(&line), "{day}");
        let agent = read(&fx.vault, "agents/claude2.md");
        assert_eq!(Note::parse(&agent).field("adapter"), Some("claude"));
        assert!(
            agent.contains("- 2026-12-07 09:59 [[Job ab12c (2026-12-07)]]: failed."),
            "{agent}"
        );
        // The legacy log entry is still written for today's readers.
        assert!(!fx.vault.root().join("log").exists());
        Ok(())
    }

    #[test]
    fn a_failure_cause_skips_the_recovery_steps_and_the_left_files() {
        let error = "Job worktree retained at /w on b.\nRun `git merge b`.: \
                     The job changed or created these files before it failed, so a usable \
                     result may exist: a.rs: the agent ran out of memory\nmore";
        assert_eq!(error_cause(error), Some("the agent ran out of memory"));
        assert_eq!(error_cause("  \n"), None);
    }

    #[test]
    fn a_merge_retry_adds_a_second_attempt_row_and_keeps_the_first() -> Result<()> {
        let fx = fixture();
        let reply = "Done: Fixed the parser.\nWent wrong: Tests were flaky.\nLeft: nothing";
        fx.vault
            .record_job(&job(reply, "blocked", Some("tests failed: cargo test"), 1))?;
        let path = "sessions/2026-12/Job ab12c (2026-12-07).md";
        let first = get_region(&read(&fx.vault, path), "attempts")
            .expect("attempts")
            .to_owned();
        // The same attempt recorded again (a dismiss) changes nothing.
        fx.vault
            .record_job(&job(reply, "blocked", Some("tests failed: cargo test"), 1))?;
        assert_eq!(
            get_region(&read(&fx.vault, path), "attempts"),
            Some(first.as_str())
        );

        fx.vault.record_job(&job(reply, "merged", None, 2))?;
        let note = read(&fx.vault, path);
        let attempts = get_region(&note, "attempts").expect("attempts");
        let rows: Vec<&str> = attempts.lines().skip(2).collect();
        assert_eq!(rows.len(), 2, "{attempts}");
        assert_eq!(rows[0], first.lines().nth(2).expect("first row"));
        assert!(rows[0].contains("| blocked | tests failed: cargo test |"));
        assert!(
            rows[1].starts_with("| 2 | 2026-12-07 11:30 | merged |  |"),
            "{}",
            rows[1]
        );
        let parsed = Note::parse(&note);
        assert_eq!(parsed.field("attempts"), Some("2"));
        assert_eq!(parsed.field("outcome"), Some("merged"));
        assert_eq!(parsed.field("report"), Some("full"));
        assert_eq!(parsed.summary(), Some("Fixed the parser."));
        let header = get_region(&note, "header").expect("header");
        assert!(
            header.contains("- Outcome: merged (attempt 2 of 2)"),
            "{header}"
        );
        assert!(!header.contains("Error:"));
        assert!(note.contains("## Done\nFixed the parser.\n"));
        assert!(note.contains("## Went wrong\nTests were flaky.\n"));
        assert!(!note.contains("## Reply"));
        // One session, listed once on its day.
        let day = read(&fx.vault, "bulletin/2026-12-07.md");
        assert_eq!(day.matches("[[Job ab12c (2026-12-07)]]").count(), 1);
        assert!(day.contains("claude2: merged. Fixed the parser."));
        Ok(())
    }

    /// Writes a finished job record to the room's `jobs/` folder.
    fn job_file(vault: &Vault, id: &str, account: &str, started: &str, run: Option<&str>) {
        let jobs = vault.root().parent().expect("room").join("jobs");
        fs::create_dir_all(&jobs).expect("jobs folder");
        let mut record = json!({
            "id": id,
            "agent": "claude",
            "account": account,
            "task": format!("Task of {id}"),
            "started": started,
            "finished": started,
            "status": "done",
            "pid": 0,
        });
        if let Some(run) = run {
            record["parent_session"] = json!(run);
        }
        fs::write(jobs.join(format!("{id}.json")), record.to_string()).expect("job record");
    }

    fn sections(done: &str) -> LeaderSections {
        LeaderSections {
            asked: Some("Fix the parser.".into()),
            done: Some(done.into()),
            ..LeaderSections::default()
        }
    }

    fn listed(vault: &Vault, path: &str) -> Vec<String> {
        Note::parse(&read(vault, path))
            .list("jobs")
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    #[test]
    fn overlapping_leaders_each_get_only_their_jobs() -> Result<()> {
        let fx = fixture();
        // Two leaders run at the same time and dispatch interleaved jobs.
        job_file(
            &fx.vault,
            "a1",
            "claude2",
            "2026-12-07T09:00:00Z",
            Some("run-a"),
        );
        job_file(
            &fx.vault,
            "b1",
            "codex",
            "2026-12-07T09:01:00Z",
            Some("run-b"),
        );
        job_file(
            &fx.vault,
            "a2",
            "claude3",
            "2026-12-07T09:02:00Z",
            Some("run-a"),
        );
        job_file(&fx.vault, "x1", "claude2", "2026-12-07T09:03:00Z", None);
        fx.vault.record_job(&JobNote {
            id: "a1",
            ..job("Done: Landed a1.\nLeft: nothing", "merged", None, 1)
        })?;

        let now = time("2026-12-07T10:00:00+01:00");
        let a = LeaderNote {
            leader: "claude",
            run: Some("run-a"),
            started: None,
            sections: sections("Fixed the parser. Two jobs."),
        };
        let first = fx.vault.leader_note_at(&a, now)?;
        assert_eq!(first, "sessions/2026-12/Session 1 (2026-12-07).md");
        let b = LeaderNote {
            leader: "codex",
            run: Some("run-b"),
            ..a.clone()
        };
        let second = fx.vault.leader_note_at(&b, now)?;
        assert_eq!(second, "sessions/2026-12/Session 2 (2026-12-07).md");
        assert_eq!(listed(&fx.vault, &first), ["a1", "a2"]);
        assert_eq!(listed(&fx.vault, &second), ["b1"]);

        let note = read(&fx.vault, &first);
        let parsed = Note::parse(&note);
        assert_eq!(parsed.field("type"), Some("session"));
        assert_eq!(parsed.field("number"), Some("1"));
        assert_eq!(parsed.field("leader"), Some("claude"));
        assert_eq!(parsed.field("run"), Some("run-a"));
        assert_eq!(parsed.field("writer"), Some("claude"));
        assert_eq!(parsed.summary(), Some("Fixed the parser."));
        assert!(note.contains("## What the person asked\nFix the parser.\n"));
        assert!(!note.contains("## Decisions"));
        let jobs = get_region(&note, "jobs").expect("jobs");
        assert!(
            jobs.contains("- [[Job a1 (2026-12-07)]] claude2: merged. Landed a1."),
            "{jobs}"
        );
        assert!(jobs.contains("- Job `a2` claude3: done"), "{jobs}");
        assert!(!jobs.contains("b1") && !jobs.contains("x1"), "{jobs}");

        // A later note of run-a lists only what run-a dispatched since its previous note.
        job_file(
            &fx.vault,
            "a3",
            "claude2",
            "2026-12-07T09:30:00Z",
            Some("run-a"),
        );
        let third = fx
            .vault
            .leader_note_at(&a, time("2026-12-07T11:00:00+01:00"))?;
        assert_eq!(listed(&fx.vault, &third), ["a3"]);
        assert_eq!(
            Note::parse(&read(&fx.vault, &third)).field("started"),
            Some("2026-12-07T10:00:00+01:00")
        );

        // The day page lists the leader sessions next to the jobs; agent pages do not.
        let day = read(&fx.vault, "bulletin/2026-12-07.md");
        assert!(
            day.contains("[[Session 2 (2026-12-07)]] codex: leader session. Fixed the parser."),
            "{day}"
        );
        assert!(day.contains("[[Job a1 (2026-12-07)]]"), "{day}");
        assert!(!read(&fx.vault, "agents/claude2.md").contains("Session"));
        Ok(())
    }

    #[test]
    fn a_leader_without_a_run_gets_the_window_of_unparented_jobs() -> Result<()> {
        let fx = fixture();
        job_file(&fx.vault, "old", "claude2", "2026-12-01T09:00:00Z", None);
        job_file(&fx.vault, "x1", "claude2", "2026-12-07T08:00:00Z", None);
        job_file(
            &fx.vault,
            "a1",
            "claude2",
            "2026-12-07T08:30:00Z",
            Some("run-a"),
        );
        let note = LeaderNote {
            leader: "agy",
            run: None,
            started: None,
            sections: sections("Did it."),
        };
        let first = fx
            .vault
            .leader_note_at(&note, time("2026-12-07T10:00:00+01:00"))?;
        assert_eq!(listed(&fx.vault, &first), ["x1"]);
        assert_eq!(
            Note::parse(&read(&fx.vault, &first))
                .field("run")
                .unwrap_or_default(),
            ""
        );
        job_file(&fx.vault, "x2", "claude2", "2026-12-07T09:30:00Z", None);
        let second = fx
            .vault
            .leader_note_at(&note, time("2026-12-07T11:00:00+01:00"))?;
        assert_eq!(listed(&fx.vault, &second), ["x2"]);
        Ok(())
    }

    #[test]
    fn exit_without_a_note_writes_a_skeleton() -> Result<()> {
        let fx = fixture();
        job_file(
            &fx.vault,
            "a1",
            "claude2",
            "2026-12-07T09:00:00Z",
            Some("run-a"),
        );
        let started = Some(time("2026-12-07T08:55:00+00:00").to_utc());
        let now = time("2026-12-07T10:30:00+01:00");
        let path = fx
            .vault
            .leader_exit_at("claude", "run-a", started, now)?
            .expect("skeleton");
        let note = read(&fx.vault, &path);
        let parsed = Note::parse(&note);
        assert_eq!(parsed.field("writer"), Some("roomia"));
        assert_eq!(parsed.summary(), Some("No leader summary. 1 job: 1 done."));
        assert!(!note.contains(NO_SUMMARY), "{note}");
        assert_eq!(parsed.field("started"), Some("2026-12-07T09:55:00+01:00"));
        assert_eq!(parsed.list("jobs"), ["a1"]);
        assert!(!note.contains("## What the person asked"));
        assert!(note.contains("## Jobs in this session"));
        // Nothing new since: a second exit writes nothing.
        assert_eq!(
            fx.vault.leader_exit_at("claude", "run-a", started, now)?,
            None
        );

        // A run that wrote its note and dispatched nothing after it gets no skeleton.
        let written = LeaderNote {
            leader: "codex",
            run: Some("run-b"),
            started: None,
            sections: sections("Did it."),
        };
        fx.vault.leader_note_at(&written, now)?;
        assert_eq!(fx.vault.leader_exit_at("codex", "run-b", None, now)?, None);
        // One dispatched after the note does get one.
        job_file(
            &fx.vault,
            "b2",
            "codex",
            "2026-12-07T09:45:00Z",
            Some("run-b"),
        );
        let late = fx
            .vault
            .leader_exit_at("codex", "run-b", None, now)?
            .expect("skeleton");
        assert_eq!(listed(&fx.vault, &late), ["b2"]);
        Ok(())
    }

    #[test]
    fn pages_owned_by_someone_else_are_left_alone() {
        let rows = [SessionRow {
            title: "Job a (2026-12-07)".into(),
            date: "2026-12-07".into(),
            account: "claude2".into(),
            outcome: "done".into(),
            summary: String::new(),
            started: "2026-12-07T10:00:00+01:00".into(),
            leader: false,
        }];
        assert_eq!(
            render_day("2026-12-07", &rows, Some("My own page.\n")),
            None
        );
        let page = render_day("2026-12-07", &rows, None).expect("page");
        assert!(page.contains("- 10:00 [[Job a (2026-12-07)]] claude2: done\n"));
        assert_eq!(
            render_day("2026-12-07", &rows, Some(&page)).as_deref(),
            Some(page.as_str())
        );
    }
}
