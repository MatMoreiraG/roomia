# T25: the gardener

`roomia vault garden` writes the prose of stub and queued notes with cheap agents
(vault plan §6.2 steps 3-7, §6.4).

## What changed

- `crates/roomia-core/src/vault/garden.rs` (now `pub mod garden`). The queue code from T23 is kept, and these parts are new:
  - **Batches** (`Vault::garden_plan`, `plan_batches`). The planner takes every collective note that is a `stub` or queued. User notes and legacy folders are skipped. Files are grouped by source folder, with at most 3,000 source lines and 8 notes per batch, and the folder's module note comes last. A file over 900 lines gets its own batch and goes as an outline. CLI commands are grouped by top-level subcommand, and single-batch groups are packed together up to 8 notes. MCP tools are batched together, settings by file, screens and programs by kind, and concepts 10 at a time. Queued batches come first. `--only PATH` keeps only the notes whose source (or a concept's `sources`) is under PATH.
  - **Packet** (`Vault::garden_packet`). It contains the rules, a Guide excerpt and the reply format. For each note it gives the sections (the required ones are marked), the word bounds and the reason the note was queued. It also includes the current note with the generated lists removed (it is left out for a bare stub), `git log -5 --format='%h %s'` and the source. The source can be:
    - an outline (`outline_text`: signatures with line ranges and first doc lines, the `//!` doc, and the bodies of items other files import, at most 2,000 lines);
    - `git diff checked..HEAD` for a refresh, when the diff is at most 300 lines;
    - module file lists;
    - command help, options and handler functions;
    - setting keys;
    - `NOTES.md` lines that name a concept.
  - **Reply parser** (`parse_reply`). It reads `=== note: TITLE ===` blocks with a `summary:` line and `## ` sections, and the `=== verdict: TITLE | not a concept ===` and `alias-of: X` verdicts. Text outside blocks is ignored. It tolerates a fence wrapped around the whole reply and fences inside sections.
  - **Validation** (`validate`, the numbers in `word_bounds` and `required_sections`). A note fails when:
    - its title is not in the batch;
    - a required section is missing or empty;
    - a section is unknown, generated, or appears twice;
    - the summary is missing, longer than one line or 120 characters, or only repeats the name;
    - its word count is outside the kind's bounds, or a section has more than 200 words;
    - an inline-code name is in neither the inventory nor `git grep -F -q` (`coverage::fact_check_with`);
    - it contains a secret.
  - **Ingest** (`Vault::garden_ingest`). A passing note:
    - replaces the prose but keeps the regions and region sections such as *From sessions*, and keeps the old `Related` and *Comments* when the reply has none;
    - is set to `written`, with `checked: HEAD`, `verified_by: []` and `authors += account`;
    - is committed as the account with the `Roomia-Kind: garden` trailer, then linked and taken off the queue.

    A failing note keeps its text and gets a `<!-- garden: not filed DATE (account): reasons -->` line. A verdict moves the concept stub to `.trash/`. `alias-of` first adds the stub's name and aliases to the target note.
  - **Log and budget**. Each run appends a line to `vault-garden.jsonl` (`GardenRun`). `spent_on(date)` and `estimate_tokens` check the run against `[vault] garden_daily_tokens`.
- `crates/roomia-core/src/vault/config.rs`: `garden_daily_tokens()` defaults to 300,000. A value of 0 turns gardening off, and invalid values fall back to the default.
- `crates/roomia-cli/src/vault.rs` and `main.rs` (`VaultAction::Garden { --plan, --apply, --only PATH, --packet N }`).
  - Without `--apply` the command lists the batches, the day's spending and the agents with `routes = ["vault"]`. `--packet N` prints batch N's prompt.
  - `--apply` calls `calls::call("auto", ...)` for each batch, one at a time, with `kind = "vault"`, read-only, `no_report`, `interactive: false` (so an account at its ask level is refused) and the plan reason `standalone: vault garden batch ID`. It then files the reply. Failed notes are retried once on another agent that has the `vault` route.
  - The run stops on a routing error that no batch can get past, or when the next call would pass the daily budget.
- `crates/NOTES.md`: a new **Garden** bullet in "Room vault".
- Fixtures: `crates/roomia-core/src/vault/fixtures/garden/{good,missing-section,invented-identifier,word-count,alias-of}.txt`.

## Verification

- `cargo test -p roomia-core --lib vault::` passed (151 tests), including 13 garden tests and the new config test. The garden tests:
  - parse each fixture reply: the good reply passes; the others fail with a missing section, an invented identifier, or a word count out of range;
  - parse the alias-of verdict and judge it, including an unknown target and a verdict on a non-concept;
  - check summary and section rules, batch cutting (folders, 8-note and 3,000-line limits, the module note last, outlines, command packing, the queue first, `--only`) and outlines;
  - check the budget sums;
  - run ingest against a real vault: a rejected reply is annotated, then a good one is filed with its regions, *From sessions*, authors, checked and queue all correct; an alias verdict moves the stub to the trash and names the target.
- `cargo test -p roomia-cli --bins` passed (61 tests). `cargo clippy` shows no warnings in the touched files.
- Smoke test on a scratch room whose workspace is this checkout: `vault init`, `inventory` and `scaffold --apply` created 579 stubs. `vault garden` then planned 192 batches for 497 notes (217 before command packing). `--only crates/roomia-core/src/vault` planned 12 batches. `--packet` printed sensible prompts. `--apply` with no `vault` route stopped with the routing message. No real gardener call was made.
- Not run:
  - `crates/roomia-cli/tests/vault.rs`, as instructed (the leader runs it).
  - The full `cargo test -p roomia-core --lib`: it has 4 failures outside the vault code (`adapter` ×2, `merge_queue`, `platform::linux`). Each fails on `git commit` in its own fixture, which this sandbox blocks.

## Left open

- Calls run one at a time, not in parallel up to the free chairs.
- Nothing starts a batch by itself when 8 notes of one folder are queued; `--apply` is manual or scheduled.
- Concept batches use the same `vault` route as files; the plan asks for a mid tier here.
- When a module's files fill the last batch, the module note can end up alone in its own batch.
- T28 (reviews after each batch) can build on `GardenRun`/`vault-garden.jsonl`. T29 (outbox) can reuse `validate` and `garden_ingest`.
