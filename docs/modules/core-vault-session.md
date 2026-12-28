# Vault Session

## Purpose

This module builds session notes from job metadata. It parses the agent's final reply into a structured report, renders a session note (Markdown with frontmatter and marked regions), and regenerates day pages (`bulletin/`) and agent pages (`agents/`) that list sessions. It also handles leader session notes written by `roomia session note` and on leader exit.

## Public Types and Functions

### Constants
- `REPLY_LINES` — 60; lines of the answer kept in the *Reply* section.
- `RAW_REPLY_LINES` — 40; lines kept in *Raw reply* (only when report is missing).
- `AGENT_JOBS` — 50; rows an agent page lists.
- `ATTEMPTS_HEAD` — Markdown table header for the *Attempts* region.

### `ReportState` enum (private)
`Full`, `Partial`, `Missing`, `Off` — how much of the report the reply carried. Method `name()` returns the string for frontmatter.

### `Report` struct (private)
Parsed report fields:
- `state: ReportState`
- `answer: String` — text before the report (the whole reply when no report).
- `done`, `went_wrong`, `decisions`, `left: Option<String>`
- `learned: Vec<String>` — one entry per non-empty line under `Learned:`.

Method `off(reply)` creates a report with `state = Off`.

### `parse_report(reply) -> Report` (private)
Parses the final reply by the rules in the module docs:
- Labels: `Done:`, `Went wrong:`, `Learned:`, `Decisions:`, `Left:` (case-insensitive, optional bullet/emphasis).
- Code fences protect lines from being labels.
- Continuation lines attach to the label above (blank line allowed between labels).
- Report ends at a markdown heading or a text line after a blank line.
- `## Report` heading before the run is dropped.
- Empty labels count as absent; absent values are `None`, never empty string.
- `Learned` becomes a list of raw strings (bullets stripped).
- Repeated labels append to the first.
- State: `Full` when Done and Left present; `Partial` when any label present; `Missing` when none; `Off` when caller requested no report.

### `declared_unfinished(reply) -> Option<String>` (private)
Returns `Some(text)` if the reply declares the work unfinished:
- `Left:` says in words the task is not finished (phrases like "not finished", "unfinished", "could not finish", etc., excluding "nothing"/"none").
- Or a line starts with `Blocked:`.
Returns `None` otherwise. Ordinary leftovers (docs, unverified checks) do not count.

### `summary(report, task) -> String` (private)
One-line summary for the session note: first sentence of `Done:` (also a `Done:` or `## Done` outside the parsed report), else `Asked: ` + first sentence of task. Clipped to `SUMMARY_CHARS`.

### Path helpers (private)
- `session_path(id, date)` — `sessions/YYYY-MM/Job <id> (date).md`
- `day_path(date)` — `bulletin/<date>.md`
- `agent_path(account)` — `agents/<account>.md`

### `attempt_rows(previous) -> BTreeMap<u32, String>` (private)
Reads earlier attempt rows from the *Attempts* region of an existing note, keyed by attempt number.

### `attempt_row(job, report) -> String` (private)
Formats one table row: attempt number, finished time, outcome, error/violation (first line), tokens, went_wrong.

### `header(job, attempts, raw) -> String` (private)
Builds the *Header* region: quoted task, agent/account/model/effort/role/chair, leader run, plan, outcome (with attempt count, seconds, tokens), merge commit, merge/error/violation/workspace warning details, changed files, raw output link.

### `render_session(job, report, date, previous) -> String` (private)
Renders the full session note:
- Frontmatter with common properties (`type`, `summary`, `writer`, `authors`, `created`, `checked`) and session-specific properties (`job`, `agent`, `account`, `model`, `effort`, `role`, `outcome`, `attempts`, `seconds`, `tokens_in`, `tokens_out`, `plan`, `merge_commit`, `started`, `parent_session`, `report`).
- Body: summary, *Header* region, *Attempts* region (merged with previous rows), agent sections (Done, Went wrong, Learned, Decisions, Left — only present ones), *Reply* region (if answer exists and report not missing), *Raw reply* region (if report missing), *Filed notes* region (preserved from previous note).

### `SessionRow` struct
What a day or agent page shows of one session:
- `title`, `date`, `account`, `outcome`, `summary`, `started`, `leader: bool`.
Methods: `time()` (HH:MM from `started`), `tail()` (outcome + summary).

### `session_rows(root, month) -> Vec<SessionRow>` (private)
Reads all session notes under `sessions/` (or a specific month), parses them, returns job sessions and leader sessions sorted by start time then title. Skips notes without a `job` field unless they are leader notes.

### `page_base(previous, skeleton) -> Option<String>` (private)
Returns the existing page text if written by Roomia (`writer: roomia`), a new skeleton if none exists, `None` if another writer owns it.

### `render_day(date, rows, previous) -> Option<String>` (private)
Renders the day page for `date` listing `rows` of that day. Updates the *Sessions* region with lines: `- HH:MM [[title]] account: outcome. summary`.

### `render_agent(job, date, rows, previous) -> Option<String>` (private)
Renders the agent page for the job's account, listing newest `AGENT_JOBS` sessions. Updates the *Jobs* region with lines: `- YYYY-MM-DD HH:MM [[title]]: outcome. summary`.

### Leader Session Notes

#### Constants
- `NO_SUMMARY` — `"The leader wrote no summary."`
- `FALLBACK_HOURS` — 24; how far back a leader without a run ID looks for jobs.

#### `LeaderJob` struct
A job as listed in a leader session note: `id`, `account`, `status`, `started`, `parent_session` (the `ROOMIA_LEADER_RUN` that dispatched it).

#### `LeaderSections` struct
The leader's six sections: `asked`, `done`, `went_wrong`, `learned`, `decisions`, `left`. `present()` returns non-empty sections in order. `is_empty()` checks if all are blank.

#### `LeaderNote` struct
Input for `roomia session note`: `leader` (account), `run` (optional run ID), `started` (optional run start), `sections: LeaderSections`.

#### `LeaderRecord` struct (private)
An existing leader note: `number`, `run`, `ended`, `jobs` (listed job IDs).

#### `leader_records(root) -> Vec<LeaderRecord>` (private)
Reads all leader session notes from the vault.

#### `jobs_for(run, jobs, records, since, now) -> Vec<&LeaderJob>` (private)
Selects jobs for a new leader note:
- With `run`: jobs whose `parent_session == run` not listed in earlier notes.
- Without `run`: jobs with no `parent_session`, not listed, started after the previous leader note's end (or `since`, or last 24 hours).

#### `job_line(job, rows) -> String` (private)
One line for *Jobs in this session*: links to the job's session note when it exists.

#### `LeaderRender` struct (private)
Holds all data for `render_leader`.

#### `leader_summary(sections) -> String` (private)
Summary for leader note: first sentence of Done, else Asked + first sentence of Asked, else first present section, else `NO_SUMMARY`.

#### `render_leader(note) -> String` (private)
Renders the leader session note: frontmatter (`type`, `summary`, `writer`, `authors`, `created`, `number`, `leader`, `run`, `started`, `ended`, `jobs`), body (summary, present sections, *Jobs in this session* region).

### `Vault` Methods

#### `leader_note(&self, note) -> Result<String>`
Writes the next leader session note (`Session N (date)`), refreshes the day page, commits. Returns the note's vault path. Uses `Local::now()` for the date.

#### `leader_exit(&self, leader, run, started) -> Result<Option<String>>`
Called on `roomia lead` exit. If the run wrote no note, or dispatched jobs after its last note, writes a skeleton note (jobs + `NO_SUMMARY`). Returns the path or `None` if nothing missing.

#### `leader_note_at(note, now) -> Result<String>` (private)
Internal implementation with explicit `now` for testing. Locks the vault, audits, computes note number, writes note, updates index, refreshes day page, commits.

## How They Fit Together

1. When a job finishes, its final reply is passed to `parse_report` to extract the structured report.
2. `render_session` builds the session note from the job metadata and report, preserving earlier attempt rows from the existing note.
3. The note is written atomically to `sessions/YYYY-MM/`.
4. `render_day` and `render_agent` regenerate the day page and agent page from all session notes on disk.
5. `roomia session note` calls `Vault::leader_note` with the leader's six sections; it writes a leader session note, updates the day page, and commits.
6. On `roomia lead` exit, `Vault::leader_exit` ensures no gap in the bulletin by writing a skeleton note if the leader dispatched jobs after its last note or wrote none.

## What It Refuses and Why

- `parse_report` treats empty labels as absent (never stores empty strings).
- `declared_unfinished` ignores ordinary `Left:` items like "docs not updated"; only explicit "task not finished" language or `Blocked:` triggers it.
- `page_base` returns `None` (caller does nothing) when a page exists with a different writer — Roomia never overwrites user-edited pages.
- `leader_note_at` refuses if the computed note path already exists (should not happen with monotonically increasing numbers).
- `leader_exit_at` returns `None` if the run already has a note and dispatched no new jobs since.

## Example Caller

```rust
// After a job finishes, the caller builds the session note
let report = parse_report(&job.full_reply);
let date = job.started.date_naive().format("%Y-%m-%d").to_string();
let previous = fs::read_to_string(&session_path).ok();
let note_text = render_session(&job_note, &report, &date, previous.as_deref());
// Write note_text to the vault, then:
let day_text = render_day(&date, &session_rows(&vault_root, None), previous_day.as_deref());
let agent_text = render_agent(&job_note, &date, &session_rows(&vault_root, None), previous_agent.as_deref());
```
