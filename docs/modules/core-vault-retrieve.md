# `roomia-core/src/vault/retrieve.rs` – Maintainer Overview

## Purpose
This module builds the *vault pointer* block that is inserted into a job prompt. It extracts relevant notes from the vault, ranks them, formats a concise block, and also provides the `find` and `log` commands for interactive use.

## Main Flow
1. **Collect notes** – `Vault::pointers` takes the vault lock and loads the notes and their index. Without a vault it returns an empty `Pointers`.
2. **Select standing rules** – `MAX_ROOM_RULES` limits how many `scope: room` rules are shown.
3. **Find matching notes** – `Vault::pointers`:
   * Path matches from `candidate_paths`, at most `MAX_POINTER_MATCHES`.
   * Term matches from the task text.
   * Keyword matches from note `keys`.
4. **Add recent failure line** – `recent_failure` checks the last `FAILURE_DAYS` for failed, blocked or timed‑out sessions.
5. **Format** – `format_pointers` builds the header, bullet lines and metadata (`block`, `shown`, `lines`, `tokens`, `stale`).
6. **Expose helpers** – `Vault::find` returns a list of `FindHit` (limited by `FIND_HITS` and `FIND_BYTES`). `Vault::log` returns a list of `LogRow`.

## Important Types & Functions
- `MAX_ROOM_RULES`, `MAX_POINTER_MATCHES`, `FAILURE_DAYS`, `FIND_BYTES`, `FIND_HITS` – module‑level limits.
- `struct Pointers` – result of `Vault::pointers`; fields `block`, `shown`, `lines`, `tokens`, `stale`.
- `struct FindHit` – one entry returned by `Vault::find`.
- `struct LogFilter` – filter criteria for `Vault::log`.
- `struct LogRow` – one session line returned by `Vault::log`.
- `impl Vault`
  - `fn pointers(&self, task: &str, candidate_paths: &[String]) -> Result<Pointers>`
  - `fn find(&self, term: &str) -> Result<Vec<FindHit>>`
  - `fn log(&self, filter: &LogFilter<'_>) -> Result<Vec<LogRow>>`
- `pub fn format_find(term: &str, hits: &[FindHit]) -> String`
- `pub fn format_log(rows: &[LogRow]) -> String`

## What It Limits & Why
- **Standing rules**: at most `MAX_ROOM_RULES` are shown. `check_room_rule_update` also refuses a note that would add one more, until another is retired.
- **Find output**: `FIND_HITS` and `FIND_BYTES` cap the notes and bytes returned.
- **Old failures**: only sessions from the last `FAILURE_DAYS` days are mentioned, so an old failure does not mislead an agent.

## Example Caller
```rust
fn show(vault: &Vault) -> Result<()> {
    let pointers = vault.pointers("Fix the race", &["src/merge_queue.rs".to_owned()])?;
    println!("{}", pointers.block);

    let hits = vault.find("merge queue")?;
    println!("{}", format_find("merge queue", &hits));

    let rows = vault.log(&LogFilter { agent: Some("claude"), ..Default::default() })?;
    println!("{}", format_log(&rows));
    Ok(())
}
```
