# Maintainer Guide: `crates/roomia-core/src/quota/limits.rs`

## Purpose
This module manages per-account usage budgets (caps and ask levels) for two rolling windows: **Weekly** and **5-hour**. It reads `budgets.toml` (or the legacy `budgets` file) from `~/.config/roomia/`, and optional per-room overrides from `room.toml` in a workspace. It validates values, migrates the legacy format on first write, and exposes `Limits` objects that the quota checker uses to decide whether a call should proceed, wait for user approval, or be refused.

## How the Parts Fit Together
- **`Period` enum**: `Weekly` and `FiveHour`. Each has a `key()` for TOML keys (`weekly`, `five_hour`) and `label()` for display. `supported(adapter)` returns true for claude/codex on both windows, and for agy only on Weekly.
- **`WindowBudget`**: Holds optional `ask` (approval threshold) and `cap` (hard limit), both `u8` percentages 1–100. `ask` must be `< cap` when both are set.
- **`Budgets` struct**: Loaded once per run. Parses `budgets.toml` into `accounts: BTreeMap<String, Entry>` where `Entry = Result<[WindowBudget; 2], String>`. Parses `room.toml` `[limits]` into `overrides` (trusted rooms only) with optional `until` expiry. Tracks `error` and `warning` per account.
- **`BudgetsFile` struct**: Wraps `Budgets` with a `TomlFile` for atomic, locked writes. On first write, migrates a legacy `budgets` file to `budgets.toml` and renames the old file to `budgets.bak`.
- **`Limit` struct**: The resolved limit for one window on one account. Fields: `ask: Option<u8>`, `cap: u8`, `key` (e.g., `"claude2 weekly"`), `path` (source file), `until: Option<String>` (expiry text), `routing_cap: Option<PathBuf>` (set later by routing). Methods: `reached(reading)`, `asks_by(reading, ahead)`, `levels()`, `share_used(reading)`, `display(window)`.
- **`Limits` struct**: A collection of `(Period, Limit)` for the windows an adapter supports. Methods: `is_empty()`, `error()`, `warning()`, `descriptions()`, `for_window()`, `for_period()`, `missing_windows()`, `validate(account)`.

## Main Flow: Loading and Resolving a Limit
1. `Budgets::load(room)` reads `config_root()/budgets.toml` (or legacy `budgets`) and, if `room` is given, `room/room.toml`.
2. Parsing validates each account name via `crate::route::valid_agent_name`, each cap 1–100, each ask `< cap`, and unknown keys that look like budget keys are errors.
3. Room overrides are only applied if `crate::trust::is_trusted(room)` returns `Ok(true)`; otherwise they are ignored and a warning is recorded.
4. Expired room overrides (`until <= now`) are dropped silently.
5. Caller calls `budgets.effective(account, adapter)` → `Limits::new` filters `Period::ALL` by `period.supported(adapter)` and calls `budgets.limit(account, period)`.
6. `limit()` merges: room override cap (if present) + general ask (kept only if `< override cap`), else general cap + general ask. The `routing_cap` field is `None` here; routing fills it later.

## Public Types and Functions a Maintainer Needs
- `Period::{Weekly, FiveHour}`, `Period::key()`, `Period::label()`, `Period::parse()`, `Period::supported(adapter)`
- `Budgets::load(room: Option<&Path>) -> Budgets`
- `Budgets::effective(&self, account: &str, adapter: &str) -> Limits`
- `Budgets::ask(&self, account: &str, period: Period) -> Option<u8>`
- `Budgets::cap(&self, account: &str, period: Period) -> Option<u8>`
- `Budgets::room_override(&self, account: &str, period: Period) -> Option<u8>`
- `Budgets::error(&self, account: &str) -> Option<&str>`
- `Budgets::warning(&self, account: &str) -> Option<&str>`
- `Budgets::accounts(&self) -> impl Iterator<Item = &str>`
- `Budgets::set(account, five_hour, weekly, room) -> Result<()>` — writes to `room.toml` or `budgets.toml`
- `Budgets::clear_room(room, account) -> Result<()>`
- `BudgetsFile::load(path) -> Result<BudgetsFile>`
- `BudgetsFile::load_default() -> Result<BudgetsFile>`
- `BudgetsFile::set_budget(account, window, ask, cap) -> Result<(), SaveError>`
- `BudgetsFile::set_window(account, window, ask, cap) -> Result<(), SaveError>`
- `BudgetsFile::unset_budget(account, window) -> Result<(), SaveError>`
- `BudgetsFile::set_caps(account, five_hour, weekly) -> Result<(), SaveError>`
- `BudgetsFile::budgets(&self) -> &Budgets`
- `BudgetsFile::configured(account, key) -> Option<&toml_edit::Value>`
- `BudgetsFile::changed_on_disk() -> Result<bool>`
- `Limit::routing(path, instance, period, cap) -> Limit` — used by routing
- `Limit::reached(&self, reading: Reading) -> bool`
- `Limit::reached_by(&self, reading: Reading, ahead: f32) -> bool`
- `Limit::asks_by(&self, reading: Reading, ahead: f32) -> bool`
- `Limit::levels(&self) -> String`
- `Limit::share_used(&self, reading: Reading) -> Option<f32>`
- `Limit::display(&self, window: &Window) -> String`
- `Limits::is_empty(&self) -> bool`
- `Limits::error(&self) -> Option<&str>`
- `Limits::warning(&self) -> Option<&str>`
- `Limits::descriptions(&self) -> impl Iterator<Item = String>`
- `Limits::for_window(&self, window: &Window) -> Option<&Limit>`
- `Limits::for_period(&self, period: Period) -> Option<&Limit>`
- `Limits::validate(&self, account: &str) -> Result<()>` — returns `LimitReached` error if invalid
- `set_budget(account, window, ask, cap) -> Result<()>` — convenience function
- `validate_room_limits(root: &toml::Table) -> Result<()>` — validates `[limits]` in `room.toml`
- Constants: `FILE_NAME`, `LEGACY_FILE_NAME`, `BACKUP_FILE_NAME`

## What It Refuses and Why
- **Refuses caps outside 1–100**: `validate_cap` returns an error for 0 or >100.
- **Refuses ask ≥ cap**: `validate_window_budget` requires `ask < cap`.
- **Refuses ask without cap**: `ask` requires `cap` to be set.
- **Refuses invalid account names**: `crate::route::valid_agent_name` must pass.
- **Refuses unknown budget-like keys**: A key like `weekly_cop` in `budgets.toml` is an error (prevents silent misconfig).
- **Refuses room limits from untrusted workspaces**: Parsed but ignored with a warning until `roomia trust` runs.
- **Refuses expired room overrides**: `until` in the past is dropped; the general limit applies.
- **Refuses concurrent writes**: `directory_lock` on the config/room directory serializes writes; `TomlFile` uses a file lock. `SaveError::ChangedOnDisk` if the file changed externally since load.
- **Refuses writes that would shadow a legacy `budgets` file created after load**: `changed_on_disk` detects this.

## Example Caller
```rust
use roomia_core::quota::limits::{Budgets, BudgetsFile, Period, set_budget};
use std::path::Path;

// Load budgets for the current user (and a room if in a workspace)
let budgets = Budgets::load(Some(Path::new("/path/to/room")));

// Get effective limits for an account on a specific adapter
let limits = budgets.effective("claude2", "claude");
if let Some(err) = limits.error() {
    eprintln!("Config error: {err}");
}
for desc in limits.descriptions() {
    println!("{desc}"); // e.g., "weekly cap 85 [general]", "5 h ask 70, cap 85 [room override]"
}

// Check if a reading reaches the cap
if let Some(limit) = limits.for_period(Period::Weekly) {
    if limit.reached(Reading::Exact(90.0)) {
        println!("Weekly cap reached");
    }
}

// Set a new budget (migrates legacy file on first write)
set_budget("claude2", Period::FiveHour, Some(60), 80)?;

// Or use BudgetsFile for multiple edits with one write
let mut file = BudgetsFile::load_default()?;
file.set_budget("codex", Period::Weekly, Some(50), 75)?;
file.set_caps("claude2", 65, 85)?;
```

## Terms a Junior May Not Know
- **Rolling window**: A time period (e.g., last 7 days, last 5 hours) that slides forward; usage is counted within that window.
- **Ask level**: A soft threshold (percentage) where the leader pauses and asks the user for approval before continuing unattended work.
- **Cap**: A hard limit (percentage); reaching it blocks further calls until the window resets.
- **Atomic write**: Write to a temp file, then rename over the target, so readers never see partial data.
- **File lock / directory lock**: `flock` on a lock file ensures only one process modifies the config at a time.
- **TOML**: Tom's Obvious Minimal Language, the config format used here.
- **Migration**: On first write, the old `budgets` file (space-separated) is converted to `budgets.toml` and backed up as `budgets.bak`.
