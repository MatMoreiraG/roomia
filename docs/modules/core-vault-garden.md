# `crates/roomia-core/src/vault/garden.rs`

## Purpose

This module is the vault gardener (§6.2 steps 3-7, §6.4): it turns stub and queued vault
notes into prose written by a read-only agent job, validates what comes back, files what
passes, and reviews what was written. The CLI driver lives in `roomia-cli/src/vault.rs`
(the auto-batch runner and the review commands); routing and `Vault::after_landing` feed
the queue.

## How the parts fit together

- **Queue**: `vault-queue.json` in the room folder holds `QueueEntry`s, most urgent first
  (`PRIORITY_MARKED`, `PRIORITY_STALE`, `PRIORITY_STUB`). `read_queue`, `queue_notes` and
  `unqueue` manage it; `person_mark` finds the person's "marked wrong/outdated" lines so
  each mark is queued once (`marks_seen` / `set_marks_seen` track that).
- **Planning**: `Vault::garden_plan` reads every note and calls `plan_batches`, which
  places each gardenable note (`gardened`, collective, not `user/`, status `stub` or
  queued) into a `Batch`. Files batch by source folder under `BATCH_LINES` /
  `BATCH_NOTES`; a file over `OUTLINE_MIN_LINES` is its own batch sent as an outline.
  Commands group by top-level subcommand, settings by file, screens/programs by kind,
  concepts `CONCEPT_BATCH_NOTES` at a time. Queued batches sort first.
- **Packets**: `Vault::garden_packet` builds the prompt — rules, a Guide excerpt, the
  reply format, then per item its sections, word bounds, the current note, `git log -5`
  of the source and the source itself (or an outline via `outline_text`). A refresh
  sends `git diff checked..HEAD` instead, chunked by `diff_chunks` into calls of at most
  `DIFF_LINES` lines, applied in order by `garden_refresh`.
- **Reply and validation**: `parse_reply` reads `=== note: TITLE ===` blocks and concept
  `=== verdict: ===` lines into `Reply`; `validate` checks a `ReplyNote` against its
  `BatchItem` and returns the reasons it fails.
- **Ingest**: `judge_reply` maps reply blocks to items (`Batch::item` matches titles
  loosely); `Vault::garden_ingest` writes passing notes (`written_text`), stamps rejected
  ones with a `<!-- garden: ... -->` comment (`rejected_text`), moves concept verdicts to
  `.trash` or merges aliases, commits as the author with the `garden` kind trailer, links
  and dequeues. `Ingested::failed` feeds the one retry on another agent.
- **Budget and order**: `estimate_tokens`, `BatchCost`/`garden_costs`, `garden_summary`,
  `GardenPlan`, `auto_batches`, `take_notes`, `note_age`/`order_notes`/`plan_order` decide
  what fits `[vault] garden_daily_tokens` and which notes go first.
- **Reviews**: `review_targets`, `review_packet`, `parse_review`, `garden_review`,
  `review_plan`/`review_summary`, `review_agents` cover the second pass (§8.3).
- **Log**: `GardenRun` lines in `vault-garden.jsonl`; `record_run`, `runs`, `spent_on`.

## Order of events in the main flow

1. `garden_plan` → `plan_batches` produces `Batch`es ordered by urgency.
2. `garden_costs` measures packets; `auto_batches` (or a manual pick) chooses which start,
   bounded by `garden.max_parallel`, free chairs and the day's token budget.
3. `garden_packet` (or `garden_refresh` for a chunked diff) produces the prompt; the CLI
   calls an agent with `ROUTE_KIND` (`"vault"`) routing.
4. `parse_reply` + `judge_reply` + `validate` decide each note's `Outcome`.
5. `garden_ingest` writes the vault under the lock, commits, links, unqueues; the caller
   records a `GardenRun` via `record_run`. Failed notes are retried once on another agent.

## Types and functions that matter most

`Batch`, `BatchItem`, `Reply`, `ReplyNote`, `Verdict`, `Ingested`, `Rejection`,
`GardenAuthor`, `GardenReply`, `GardenRun`, `Review`, `ReviewState`, `PendingReview`,
`ReviewAgent`, `ReviewPlan`, `GardenPlan`, `GardenSummary`, `BatchCost`, `NoteAge` — and
the `Vault` methods `garden_plan`, `garden_packet`, `garden_costs`, `garden_ingest`,
`garden_refresh`, `garden_review`, `review_plan`, `review_targets`, `review_packet`.
Free functions: `plan_batches` (crate), `parse_reply`, `validate`, `word_bounds`,
`required_sections`, `gardened`, `estimate_tokens`, `take_notes`, `auto_batches`,
`order_notes`, `note_age`, `garden_summary`, `review_summary`, `parse_review`,
`review_state`, `in_review_sample`, `review_agents`, `rank_reviewers`, `default_reviewer`,
`cheap_reviewer`, `spent_on`, `record_run`, `runs`, `diff_chunks`, `outline_text`.

## What it refuses and why

- `place` skips notes that are not gardened kinds, belong to the user, sit outside their
  kind's folder, are `removed`, or are neither stub nor queued — only stubs and queued
  notes get prose.
- `validate` rejects: a missing/empty/over-long or name-repeating summary, text after the
  summary (multi-line), unknown or duplicated or generated sections, a missing or empty
  required section, prose outside `word_bounds`, a section over `SECTION_WORDS`, any inline
  name the inventory and `git grep -F -q` probe cannot find, and anything `scan_secrets`
  flags. A rejected note keeps its old text plus the reasons comment; nothing half-written
  is filed.
- `judge_reply` rejects a verdict on a non-concept note, an `alias-of` naming no note, and
  any batch item missing from the reply ("missing from the reply").
- `garden_refresh` stops at the first failing chunk: the note gets the rejection comment
  and is committed once, earlier chunks' prose already merged in.
- `garden_ingest` reports "the note is gone" for a note deleted since planning; alias and
  removal move the stub to `.trash` via `write_numbered` rather than deleting outright.
- Budget: `auto_batches` skips a batch whose estimate exceeds `tokens_left` and
  `fitting_count` caps the count at what the day allows; the default
  `DEFAULT_DAILY_TOKENS` is 0, so no garden spend happens until configured.

## Example caller

```rust
fn file_reply(
    vault: &Vault, batch: &Batch, reply: &str, account: &str, inventory: &Inventory,
) -> Result<Ingested> {
    let by = GardenAuthor { account, job: None };
    vault.garden_ingest(batch, reply, &by, inventory)
}
```
