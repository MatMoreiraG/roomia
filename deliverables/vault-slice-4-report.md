# Vault slice 4

`roomia note comment` adds a stamped line under `## Comments`. `roomia note ok` records the project commit and adds the confirmation. In projects without Git, `ok` refreshes the saved anchor baseline. Jobs queue changes in their outbox for landing. A queued confirmation uses the landed commit, or the base commit on dismissal. Jobs in the shared checkout use the commit at job end. A job can edit a note owned by its account through the core outbox and can supersede an existing note by filing a new one with `supersedes`.

The leader and user can mark a note `wrong` or `outdated`. `--reason TEXT` supplies a reason. Without it, the comment records the mark itself. The active leader can accept or reject decisions and rules and close issues with `done` or `dropped`. Plain terminal comments and marks are authored as `user`. Direct `note new` retains the existing room-operator behavior, including the leader's `--scope room` option. Core user saves, copies and deletes commit as `user`. A copy gets `copied_from`, and deletes move to `.trash/`.

The vault lock covers the audit and each trusted save. The audit runs `git status` in the vault before job dispatch, at job completion and ingest, and before direct or outbox saves. It uses the committed note's `writer` to recognize protected content, including edits that remove the field. It preserves staged and unstaged versions when both changed. With no running jobs, it commits the edited text as a user copy. With running jobs, it writes the text to `vault-quarantine/` and appends a `vault_edit_quarantined` event to `vault-metrics.jsonl` with the job IDs and preserved filenames. It restores protected notes from the vault's own `HEAD` and leaves writerless notes and their staging alone. Job attribution uses the running jobs observed at audit boundaries, including the job whose completion is being recorded.

The bwrap read-only mount was skipped as requested. The Git audit enforces the vault's write channel for uncommitted edits. The report has a narrow `.gitignore` exception so Roomia's automatic save includes it.

## Files

- `crates/roomia-cli/src/main.rs` and `crates/roomia-cli/src/vault.rs` wire command parsing and actor resolution.
- `crates/roomia-core/src/jobs.rs`, `crates/roomia-core/src/vault.rs` and `crates/roomia-core/src/vault/{audit,job,metrics,note,retrieve,write}.rs` implement audited saves, job ingest, note permissions and rule-cap checks.
- `crates/roomia-core/src/vault/tests.rs` and `crates/roomia-cli/tests/vault.rs` cover protected and personal edits, staged and unstaged recovery, comments and confirmations, refusal paths, user copies and trash, leader status transitions, and the standing-rule cap.
- `crates/NOTES.md` documents the write paths and audit. `.gitignore` allows this report to land.

## Verification

- The standalone `rustc` build used cached dependencies and passed all 26 core vault tests and 12 CLI vault tests.
- Standalone `rustfmt --check` passed for the changed Rust files. The standalone Clippy driver passed with warnings denied for the core test target, CLI binary and CLI vault test target. `git diff --check` passed.
- A temporary Git repository under `/var/tmp` verified the staged and unstaged status format, restoring only the targeted note, and committing a move into `.trash/` while preserving unrelated staged content.
- A CLI smoke test verified that `note status` refused the user shell and committed as the registered leader account.
- The workspace commands `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, and `cargo test` were skipped under the sandbox's Cargo restriction.
- The vault design and merged vault notes were available. The three earlier report files were absent from the chair checkout and room deliverables.
