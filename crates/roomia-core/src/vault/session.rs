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
//!   markdown heading, or at the first text line that follows a blank line. Chatter after a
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
//! - the summary: the first sentence of Done, else `Asked: ` and the first sentence of the task;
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

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    path::{Path, PathBuf},
};

use super::{
    CODE_WRITER,
    generated::{get_region, set_region},
    job::JobNote,
    note::{Frontmatter, Note, SUMMARY_CHARS, Value},
    schema::{self, COMMON_PROPERTIES, Kind, Source},
};

/// Lines of the answer kept in *Reply*.
const REPLY_LINES: usize = 60;
/// Lines of the reply kept in *Raw reply*.
const RAW_REPLY_LINES: usize = 40;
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
    let lines = classify(reply);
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
    let line = line.trim();
    is_heading(line)
        && line
            .trim_start_matches('#')
            .trim()
            .trim_end_matches(':')
            .trim()
            .eq_ignore_ascii_case("report")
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

/// The session note's one-line summary.
pub(crate) fn summary(report: &Report, task: &str) -> String {
    let text = match &report.done {
        Some(done) => first_sentence(done),
        None => format!("Asked: {}", first_sentence(task)),
    };
    clip(text.trim(), SUMMARY_CHARS)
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

fn header(job: &JobNote<'_>, attempts: u32, raw: &str) -> String {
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
    }
    let _ = writeln!(out, "- Raw output: {raw}");
    out
}

fn raw_link(id: &str) -> String {
    // sessions/YYYY-MM/ sits two folders below the vault, which sits in the room.
    format!("[jobs/{id}.md](../../../jobs/{id}.md)")
}

fn region_block(name: &str) -> String {
    format!(
        "{}\n{}\n",
        super::generated::begin_marker(name),
        super::generated::end_marker(name)
    )
}

/// The session note of `job`, first recorded on `date`. `previous` is the note as it stands,
/// whose earlier attempt rows are kept.
pub(crate) fn render_session(
    job: &JobNote<'_>,
    report: &Report,
    date: &str,
    previous: Option<&str>,
) -> String {
    let mut rows = attempt_rows(previous);
    rows.insert(job.attempt.max(1), attempt_row(job, report));
    let attempts = rows.keys().copied().max().unwrap_or(1);
    let summary = summary(report, job.task);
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
    text = set_region(&text, "header", &header(job, attempts, &raw));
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
    text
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

/// The job session notes under `sessions/` (only `sessions/<month>/` when given).
pub(crate) fn session_rows(root: &Path, month: Option<&str>) -> Vec<SessionRow> {
    let base = root.join(Kind::Session.folder());
    let folders: Vec<PathBuf> = match month {
        Some(month) => vec![base.join(month)],
        None => fs::read_dir(&base)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| path.is_dir())
                    .collect()
            })
            .unwrap_or_default(),
    };
    let mut rows = Vec::new();
    for folder in folders {
        let Ok(entries) = fs::read_dir(&folder) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("md") {
                continue;
            }
            let Some(title) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let note = Note::parse(&text);
            if note.kind() != Some(Kind::Session) || note.field("job").is_none() {
                continue;
            }
            let date = title
                .rsplit_once(" (")
                .and_then(|(_, date)| date.strip_suffix(')'))
                .or(note.created())
                .unwrap_or_default();
            rows.push(SessionRow {
                title: title.to_owned(),
                date: date.to_owned(),
                account: note.field("account").unwrap_or_default().to_owned(),
                outcome: note.field("outcome").unwrap_or_default().to_owned(),
                summary: note.summary().unwrap_or_default().to_owned(),
                started: note.field("started").unwrap_or_default().to_owned(),
            });
        }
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
        .filter(|row| row.account == job.account)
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

#[cfg(test)]
mod tests {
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
            role: Some("contributor"),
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
        }
    }

    struct Fixture {
        _dir: tempfile::TempDir,
        vault: Vault,
    }

    fn fixture() -> Fixture {
        let dir = tempfile::tempdir().expect("temporary folder");
        let workspace = dir.path().canonicalize().expect("canonical");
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
        assert_eq!(parsed.summary(), Some("Asked: Fix the parser."));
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
        assert!(
            day.contains(
                "- 09:59 [[Job ab12c (2026-12-07)]] claude2: failed. Asked: Fix the parser."
            ),
            "{day}"
        );
        let agent = read(&fx.vault, "agents/claude2.md");
        assert_eq!(Note::parse(&agent).field("adapter"), Some("claude"));
        assert!(
            agent.contains("- 2026-12-07 09:59 [[Job ab12c (2026-12-07)]]: failed."),
            "{agent}"
        );
        // The legacy log entry is still written for today's readers.
        assert!(read(&fx.vault, "log/jobs/2026-12/ab12c.md").contains("Reply: I'm sorry"));
        Ok(())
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

    #[test]
    fn pages_owned_by_someone_else_are_left_alone() {
        let rows = [SessionRow {
            title: "Job a (2026-12-07)".into(),
            date: "2026-12-07".into(),
            account: "claude2".into(),
            outcome: "done".into(),
            summary: String::new(),
            started: "2026-12-07T10:00:00+01:00".into(),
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
