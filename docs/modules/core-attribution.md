# Attribution

## Purpose

This module determines which AI, if any, wrote a given Git commit. It reads commit metadata (subject, trailers, ancestry) and runs an ordered chain of resolvers. The first resolver that answers wins. It is used for the Project tab's blame view and for job fact lookup.

## Public Types and Functions

### Constants (trailer keys)
- `JOB_TRAILER` — `"Roomia-Job"`; names the job that made the commit (rule 1).
- `AGENT_TRAILER` — `"Roomia-Agent"`; the account that ran the job (with rule 1).
- `MODEL_TRAILER` — `"Roomia-Model"`; the model alias the job recorded (with rule 1).
- `LEADER_TRAILER` — `"Roomia-Leader"`; the leader account that made the commit (rule 5).
- `CO_AUTHOR_TRAILER` — `"Co-Authored-By"`; for known AI tool identities (rule 6).
- `BATCH` — 256; commits read per `git log` call.
- `COMMIT_FORMAT` / `MARK_FORMAT` / `NO_SIGNATURE` — `git log` format strings.

### `CommitFacts` struct
What the chain reads from one commit:
- `sha: String`
- `parents: Vec<String>`
- `author: String` — git author name (no mailmap).
- `subject: String`
- `trailers: Vec<(String, String)>` — unfolded trailers in order.
Methods: `trailer_values(key)` returns iterator of values for a trailer key (case-insensitive). `trailer(key)` returns first non-empty trimmed value. `is_merge()` checks `parents.len() > 1`.

### `JobMark` enum
Which mark tied a commit to its job:
- `Trailer` — rule 1 (`Roomia-Job` trailer).
- `Subject` — rule 2 (`Roomia chair job <id>`).
- `StagedSubject` — rule 2 with `(staged changes)`.
- `MergeSubject` — rule 3 (`Merge roomia chair job <id>`).
- `Ancestry` — rule 4 (brought in by a Roomia merge).

### `Origin` enum
Where a commit came from:
- `Job { id, mark, merge, merged_by, agent, model }` — work of a Roomia job. `merge: true` for merge commits (rules 1 and 3). `merged_by` is the merge commit SHA for `Ancestry`. `agent`/`model` from trailers (rule 1 only).
- `Leader { account }` — a Roomia leader commit (rule 5).
- `OutsideAi { tool }` — known AI tool via `Co-Authored-By` (rule 6). Less certain than Roomia marks.
- `Unmarked { author }` — nothing Roomia can read (rule 7). Never "you"; leader commits carry the user's identity.
- `NotCommitted` — the all-zero ID blame gives to uncommitted lines.

Methods:
- `job_id() -> Option<&str>` — returns the job ID for `Job` variants.
- `label() -> String` — one line for a blame card (e.g., `"Roomia job ab12c"`, `"Merge of Roomia job ab12c"`, `"Roomia leader (claude1)"`, `"AI outside Roomia (Claude)"`, `"No Roomia mark (Pat Person)"`, `"Not committed yet"`).

### `OriginResolver` trait
One rule of the origin chain. `resolve(&self, commit: &CommitFacts) -> Option<Origin>`.

### Resolver Implementations (rule order)

1. **`JobTrailer`** — Reads `Roomia-Job` trailer; validates with `jobs::is_job_id`. Returns `Origin::Job` with `mark = Trailer`, `merge = commit.is_merge()`, `agent`/`model` from companion trailers. Ignores non-job-ID values.

2. **`ChairSubject`** — Parses subject via `workspace::parse_job_subject`. `JobSubject::Chair { id, staged }` returns `Origin::Job` with `Subject` or `StagedSubject`.

3. **`MergeSubject`** — Parses subject for `JobSubject::Merge { id }`. Returns `Origin::Job` with `MergeSubject`, `merge = true`.

4. **`Ancestry`** (struct, see below) — Commits brought in by Roomia merges.

5. **`LeaderTrailer`** — Reads `Roomia-Leader` trailer. Returns `Origin::Leader`.

6. **`OutsideAiTrailer`** — Scans `Co-Authored-By` trailers through `outside_tool`. Matches exact tool emails (`TOOL_EMAILS`), vendor domains with matching name prefix (`TOOL_DOMAINS`), or GitHub bot logins (`TOOL_LOGINS`). Never matches on a word of a person's name.

### `outside_tool(value) -> Option<&'static str>` (private)
Parses `Name <email>`. Checks:
- Exact email in `TOOL_EMAILS` (anthropic.com → Claude, cursor.com → Cursor).
- Domain in `TOOL_DOMAINS` and name starts with tool name (anthropic.com + "Claude", openai.com + "Codex", cursor.com + "Cursor", google.com + "Gemini").
- GitHub no-reply address with login in `TOOL_LOGINS` (copilot, claude[bot], chatgpt-codex-connector[bot], gemini-code-assist[bot], cursor[bot]).
Returns tool name or `None`.

### `resolve(commit, ancestry) -> Origin`
Runs the six resolvers in order; returns first `Some`, else `Origin::Unmarked { author: commit.author }`.

### `Update` enum
How `Ancestry::update` brought the map to the new HEAD:
- `Unchanged` — HEAD did not move.
- `Extended` — old HEAD is ancestor of new; only new merges read.
- `Rebuilt` — history rewritten or first read; all merges read.

### `Ancestry` struct
Rule 4 implementation. Fields: `head: Option<String>`, `jobs: HashMap<String, (String, String)>` (commit SHA → (job ID, merge SHA)).

Methods:
- `build(repo) -> Result<Self>` — builds map at current HEAD.
- `head() -> Option<&str>` — the HEAD the map was read at.
- `job_of(sha) -> Option<(&str, &str)>` — job ID and merge SHA for a commit.
- `update(repo) -> Result<Update>` — brings map to current HEAD. If old HEAD is ancestor of new, reads merges in `old..new`; else clears and rebuilds from all merges.
- `read(repo, new, old)` (private) — reads Roomia merges via `git log --merges --topo-order --reverse`. For each merge with a job mark (trailer or subject), runs `brought_in` to get commits from second parent not in first, stopping at commits with another job's mark. Oldest merge that brought a commit in keeps it.

### `brought_in(repo, id, first, second) -> Result<Vec<String>>` (private)
Runs `git log MARK_FORMAT second ^first`. For each commit, checks rules 1–3 for a *different* job ID. If found, excludes that commit and everything below it (via `git rev-list` with exclusions). Returns the commit SHAs this merge brought in for `id`.

### `OriginResolver for Ancestry`
`resolve` calls `job_of(commit.sha)`; returns `Origin::Job` with `Ancestry` mark and `merged_by`.

### `Attributor` struct
Caches origins per repository until HEAD moves.
- `repo: PathBuf`
- `ancestry: Ancestry`
- `origins: HashMap<String, Origin>`

Methods:
- `new(repo) -> Result<Self>` — builds `Ancestry` at current HEAD.
- `ancestry() -> &Ancestry`
- `refresh() -> Result<Update>` — calls `ancestry.update`; clears `origins` cache if HEAD moved.
- `origin(sha) -> Result<Origin>` — returns origin for one commit (fetches if not cached).
- `origins(shas) -> Result<HashMap<String, Origin>>` — batch lookup. Zero SHAs (uncommitted lines) become `NotCommitted`. Cached hits returned directly. Missing fetched in batches of `BATCH` via `commit_facts`.

### `commit_facts(repo, shas) -> Result<Vec<CommitFacts>>`
Runs `git log --no-walk=unsorted COMMIT_FORMAT <shas...>`. Parses each record into `CommitFacts`. Validates SHA format (4–64 hex digits). Ensures git returned one fact per requested SHA.

### `parse_commit(record) -> CommitFacts` (private)
Parses a `%x1e`-terminated record: SHA, parents, author, subject, trailers.

### `parse_trailers(text) -> Vec<(String, String)>` (private)
Parses `Key: value` lines from `git log --format=%(trailers:only,unfold)`.

### `records(text) -> Iterator<&str>` (private)
Splits on `%x1e` (RECORD), trims leading newline, filters empty.

### `is_zero(sha) -> bool` (private)
True for all-zero SHA-1 (40) or SHA-256 (64) — blame's ID for uncommitted lines.

### `head_commit(repo) -> Result<Option<String>>` (private)
Runs `git rev-parse --verify -q HEAD^{commit}`.

### `is_ancestor(repo, older, newer) -> Result<bool>` (private)
Runs `git merge-base --is-ancestor older newer`.

### `git(repo, args) -> Result<String>` (private)
Runs git with `-c log.showSignature=false`; ensures success, returns stdout.

## Job Facts for Blame Cards

### `FactsSource` enum
Where job facts came from:
- `Record { path }` — `jobs/<id>.json`.
- `SessionNote { path }` — vault session note (record gone).
- `Missing` — neither exists.

### `JobFacts` struct
What the room knows of a job for the blame card:
- `id`, `room` (state folder), `source: FactsSource`
- `agent`, `account`, `model`, `effort`, `role` (canonicalized), `task` (first line), `status`, `started`, `finished`
Method `label()` — one line: `"Roomia job <id>, agent (model)"` or `"Roomia job \`<id>\` (no record in this room)"`.

### `job_facts(room, id) -> JobFacts`
Reads `jobs/<id>.json` if valid job ID; else falls back to newest matching session note in `vault/sessions/`; else `Missing`. Never guesses.

### `JobFactsCache` struct
Caches `JobFacts` per job, re-reads when record's mtime changes. Session notes and missing are not cached (record may appear).
- `new(room) -> Self`
- `get(id) -> JobFacts` — returns cached if mtime unchanged; else re-reads. Caches only `Record` source.

## How They Fit Together

1. `Attributor::new(repo)` builds the `Ancestry` map at the current HEAD by reading all Roomia merges (`git log --merges`) and, for each, the commits it brought in (`git rev-list second ^first`), stopping at foreign job marks.
2. `Attributor::origins(shas)` resolves each commit by running the six-rule chain. `Ancestry` is rule 4; it answers for commits brought in by merges.
3. `Attributor::refresh()` updates the ancestry map when HEAD moves; on rewrite (`Rebuilt`) the cache is cleared so no stale SHAs survive.
4. `job_facts(room, id)` provides the human-readable facts (agent, model, task line) for a job ID found by attribution. It prefers the room's job record, falls back to the vault session note.
5. `JobFactsCache` avoids re-reading the record on every blame line; it invalidates on mtime change.

## What It Refuses and Why

- `JobTrailer` ignores `Roomia-Job` values that are not valid job IDs (prevents trailer injection).
- `Ancestry::read` skips a merge if `brought_in` fails (e.g., parent missing in shallow clone) — does not guess.
- `brought_in` stops at any commit carrying another job's own mark (rules 1–3) and excludes it and its ancestors. A job started from another job's saved work does not take that job's commits.
- `Attributor::origins` returns an error if `git log` does not report a requested SHA (corrupt or missing object).
- `commit_facts` validates SHA format (4–64 hex digits) before calling git.
- `job_facts` returns `Missing` for non-job-ID strings (never turns them into paths).
- `JobFactsCache` only caches `Record` source; session notes are re-read every time because the record may appear later.

## Example Caller

```rust
// Blame view: attribute a list of commit SHAs
let mut attributor = Attributor::new(&repo_path)?;
let origins = attributor.origins(&["abc123", "def456"])?;

for (sha, origin) in origins {
    println!("{} {}", sha, origin.label());
    if let Some(job_id) = origin.job_id() {
        let facts = job_facts(&room_path, job_id);
        println!("  {}", facts.label());
    }
}

// On HEAD move (e.g., after a merge lands)
attributor.refresh()?; // clears cache if Rebuilt
```
