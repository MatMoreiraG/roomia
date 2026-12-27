# Call Policy

## Purpose

This module defines how Roomia evaluates and configures a call before it is dispatched. It holds the constants, types, and functions that turn a caller's request (model, effort, timeout, role, etc.) into the concrete values the agent receives, and it enforces the room's policies around defaults, approvals, and limits.

## Public Types and Functions

### Constants
- `DEFAULT_TIMEOUT` — 10 minutes; the idle timeout for a call unless overridden.
- `DEFAULT_HARD_TIMEOUT` — 60 minutes; the absolute wall-clock limit.
- `DEFAULT_PROGRESS_CHARS` — 400; how many characters of progress output to keep.
- `DEFAULT_WORKTREES` — `true`; writing jobs get their own Git checkout unless the room disables it.
- `DEFAULT_BUILD_RETENTION_DAYS` — 7; days a blocked, failed or cancelled job keeps its build folders after its record ended.
- `DEFAULT_CARD_READ_MINUTES` — 30; a leader must have read an agent's card within this window to call it.

### `CallDefaultDiff`
Captures the difference between a call's requested model/effort and the account's `call_defaults` (the "star" entry in `settings.json`). Fields: `default_model`, `requested_model`, `default_effort`, `requested_effort`. Method `detail()` returns a human-readable string for the approval card.

### `check_call_default(account, default, model, effort, model_reason)`
Compares the call's model and effort against the account's `call_defaults`. If the call matches the default (or an `approved_models` entry at the default effort), returns `Ok(None)`. If it differs and no `model_reason` is given, refuses with a precise error message. With a non-empty `model_reason`, returns `Ok(Some(diff))` so the caller can ask for approval in the app.

### `CallVerdict`
Result of `model_verdict`:
- `Direct` — both model and effort marks are `Direct`; the call runs without asking.
- `Ask { reason }` — the call needs approval; `reason` explains why.
- `Refuse { reason }` — the call is blocked; `reason` says what is blocked.

### `model_verdict(settings, account, default, model, effort)`
Judges a call by the account's `model_permissions` marks. A missing model or effort falls back to `call_defaults`. The stricter mark wins: any `Blocked` refuses; `Direct` requires both marks to be `Direct` (an unnamed effort counts as `Direct`); anything else asks. A missing model with no default asks.

### `validate_outside_plan_reason(reason)`
Accepts any non-empty trimmed string as a reason for a call made outside a plan; returns the trimmed reason or an error.

### `Notes` enum
`Pointer` (default), `Brief`, `None` — controls what the prompt asks the agent to include from the vault.

### `PromptOptions`
- `notes: Notes`
- `reply_lines: usize` (default 5)
- `report: bool` (default `true`) — whether the final reply should be a structured report.

### `ReportForm` enum
- `Long` — five sections, up to `reply_lines + 3` lines.
- `Short` — two lines (`Done:` and `Left:`), for jobs estimated under `report_after_minutes`.

Method `suffix(reply_lines)` returns the prompt text that replaces the footer.

### `OnMaxContext` enum
`FreshSummary` (default) or `Compact` — what to do when the conversation hits the context limit.

### `parse_session(value)` / `Continue` enum
Parses `"fresh"` or `"continue"` (bool) or a job ID string into `Continue::Latest(bool)` or `Continue::Job(String)`.

### `SessionOptions`
- `continuation: Continue` (default `Latest(false)`)
- `max_context: u64` (default 120,000)
- `on_max_context: OnMaxContext` (default `FreshSummary`)

### `CallPreset`
Named presets (`low`, `standard`, `high`) with `max_context`, `reply_lines`, `effort`, `timeout`. `CALL_PRESETS` array holds the three. `effort_for(adapter, model)` returns `None` for agents that don't take effort (e.g., agy). `resolve(overrides, adapter, model)` merges explicit overrides with the preset.

### `PresetOverrides` / `PresetValues`
Overrides passed by the caller; resolved concrete values.

### `Mode` enum
`Sync` (default), `Background`, `Auto` — how a call the caller waits on runs.

### `Runner` enum
`Inline` (default) or `Detached` — whether calls run in the caller's process or through a detached `job-run` runner. `RUNNER_VAR` ("ROOMIA_CALLS_RUNNER") overrides the room setting per process tree.

### `Overrides` (private)
Temporary values parsed from `[calls]` in `room.toml`.

### `OnConflict` enum
`AskLeader` (default), `SameAgent`, `Resolver` — what the merge gate does on a conflict.

### `LandWhenDirty` enum
`IfDisjoint` (default), `Never` — whether to land when the workspace has uncommitted changes.

### `ReviewMode` enum
`None`, `Leader` (default), `Always`: whether the leader reviews before landing. `Leader` holds a job only when it left the files or shell commands it declared, `Always` holds every job that changed something.

### `MergePolicy`
Settings from `[merge]`: `review`, `on_conflict`, `resolver_agent`, `test_timeout`, `retry_failed_test`, `max_retests`, `excerpt_lines`, `land_when_dirty`, `sandbox_tests`, `skip_docs_tests` (default false: a change of only Markdown and `docs/` pages is tested; true lands it without tests), `batch` (default false: every job merges alone), `max_parallel_gates` (default 2), `gate_test_threads` (optional integer, at least 1, unset by default). `take(table)` parses and validates.

### `TestPolicy`
Settings from `[tests]`: `command`, `always` folders, `env`, `folders` map.

### `CheckPolicy`
Settings from `[check]`: `enabled`, `max_resumes`, `stop_without_progress`, `token_budget`, `error_lines`.

### `AdmissionPolicy`
Settings from `[admission]`: `enabled`, `policy` (memory/CPU limits). `gate(room)` returns a `Gate` or `None`.

### `LeaderPolicy`
Settings from `[leader]`: `require_model_reason`, `max_unread`, `card_read_minutes`. The room's
`[leader] view` (the app's leader pane view) is checked here too and read by
`settings::room_leader_view`.

### `auto_chairs(ram_bytes, threads)` / `auto_min_free_mem(ram_bytes)`
Defaults for `[room] chairs` and `min_free_mem`.

### `RoomPolicy`
The complete parsed policy for a room. Fields cover every table in `room.toml` (`room`, `accounts`, `calls`, `mcp`, `workspace`, `merge`, `tests`, `check`, `admission`, `leader`). `load(room)` reads and parses `room.toml`. `runner()` applies the `ROOMIA_CALLS_RUNNER` env override. `background(mode, hard_timeout)` decides `Auto` mode. `requires_short_report(estimate)` and `report_form(estimate)` pick the report form. `worktrees()` returns the effective worktrees setting.

### `parse_duration(value)`
Parses strings like `"90s"`, `"5m"`, `"2h"` into `Duration`.

### `sandbox_home(room)` / `sandbox_settings(root)`
Reads `[sandbox]` home and hide lists from a parsed `room.toml`.

## How They Fit Together

1. A caller provides explicit options (model, effort, timeout, preset, etc.).
2. `CallPreset::resolve` merges explicit values with the chosen preset, dropping effort for agents that don't take it.
3. `RoomPolicy::load` reads the room's `room.toml` and builds the full policy, including defaults for missing tables.
4. `check_call_default` enforces the account's `call_defaults`: a deviation without a `model_reason` is refused; with a reason it yields a `CallDefaultDiff` for the approval flow.
5. `model_verdict` checks `model_permissions` marks and returns a `CallVerdict` (`Direct`, `Ask`, `Refuse`).
6. `RoomPolicy` methods (`background`, `report_form`, `worktrees`, `runner`) turn the parsed policy into decisions the dispatcher uses.
7. `MergePolicy`, `TestPolicy`, `CheckPolicy`, `AdmissionPolicy`, `LeaderPolicy` are sub-policies used by the merge queue, test runner, check gate, admission gate, and leader logic respectively.

## What It Refuses and Why

- `check_call_default` refuses a model/effort change without a `model_reason` (prevents silent deviation from the account's configured defaults).
- `model_verdict` refuses when a model or effort is marked `Blocked` for the account.
- `MergePolicy::take` refuses an empty `resolver_agent` when `on_conflict = "resolver"`.
- `CheckPolicy::take` refuses `error_lines = 0`.
- `RoomPolicy::parse` refuses unknown top-level keys in `room.toml`, non-positive `chairs`, invalid `min_free_mem`, `max_parallel_gates < 1`, and `gate_test_threads < 1`.
- `parse_duration` refuses zero or negative durations.
- `sandbox_settings` refuses unknown keys under `[sandbox]`.

## Example Caller

```rust
// A CLI command building the call options for an auto-routed job
let preset: CallPreset = "standard".parse()?;
let overrides = PresetOverrides {
    max_context: Some(150_000),
    effort: Some(Effort::High),
    ..Default::default()
};
let values = preset.resolve(overrides, "codex", Some("gpt-4"));

// Load room policy
let policy = RoomPolicy::load(&room.path())?;
let runner = policy.runner()?;
let mode = Mode::Auto;
let background = policy.background(mode, values.timeout);

// Check account defaults
let diff = check_call_default(
    "codex1",
    settings.call_defaults.get("codex1"),
    Some("gpt-4"),
    Some("high"),
    Some("need deeper reasoning"),
)?;

// Check model permissions
let verdict = model_verdict(&settings, "codex1", settings.call_defaults.get("codex1"), Some("gpt-4"), Some("high"));
match verdict {
    CallVerdict::Direct => { /* dispatch */ }
    CallVerdict::Ask { reason } => { /* request approval */ }
    CallVerdict::Refuse { reason } => { /* refuse */ }
}
```
