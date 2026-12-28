# Maintainer Guide: `crates/roomia-core/src/models.rs`

## Purpose
This module defines the model catalog that the Settings "Models and efforts" page shows for each account. It knows which models an account can actually pick (`ModelState::Available`), which are locked by the plan (`Locked`), and which are only known from static tables (`Unconfirmed`). It also refreshes live catalogs from CLIs (agy, codex, cursor, devin, opencode) at most once per hour, caches the results, and falls back to built-in tables when a CLI is unavailable.

## How the Parts Fit Together
- **Public enums and structs**: `ModelState` (Available/Locked/Unconfirmed), `ModelTier` (Opus/Sonnet/Haiku), `ModelChoice` (one dropdown row), `PlanKind` (Free/Paid), `Catalog` (snapshot of a CLI's model list), `CatalogSnapshot` (catalog plus freshness and error metadata).
- **Core functions**: `models_for(agent, plan)` returns the dropdown rows for an account using the cached catalog; `models_for_listed(agent, plan, listed)` overrides with a live CLI list when available.
- **Catalog refresh**: `Catalog::load_snapshot(program, config)` runs the CLI (e.g., `agy models`, `codex debug models`) if the last attempt was over an hour ago, parses the output into `CatalogModel` entries, and atomically updates a per-account JSON cache file under `~/.cache/roomia/accounts/...`. `Catalog::cached_snapshot` reads the cache without running a CLI.
- **Effort handling**: `efforts_for(program, model)` returns the reasoning efforts a model accepts. Agy models embed the effort in the id (`gemini-4-carbon-high`); the module splits and composes these via `split_agy_model` / `compose_agy_model`. `fit_effort` picks a valid effort preferring the current one, then medium, then low, then the first reported.
- **Display names**: `display_name(id)` turns raw ids like `claude-opus-5-5` into readable labels like `Opus 5.5`, stripping `-free` suffixes and formatting versions.

## Main Flow: Building the Dropdown
1. Caller invokes `models_for("claude2", "Pro")`.
2. `program_of("claude2")` → `"claude"`.
3. `Catalog::cached("claude", config)` reads the on-disk cache (or returns empty for unsupported programs).
4. `Catalog::choices("claude", "Pro")` iterates cached `CatalogModel` entries, calls `choice()` for each to attach `ModelState`, `free`, `tier`, `variants`, and `effort_in_id`.
5. `choice()` checks `plans::refused_on_plan` to decide `Locked` vs `Available`/`Unconfirmed`.
6. Resulting `Vec<ModelChoice>` goes to the UI.

## Public Types and Functions a Maintainer Needs
- `ModelState`, `ModelTier`, `ModelChoice`, `PlanKind`, `Catalog`, `CatalogSnapshot`
- `models_for(agent: &str, plan: &str) -> Vec<ModelChoice>`
- `models_for_listed(agent: &str, plan: &str, listed: &[String]) -> Vec<ModelChoice>`
- `efforts_for(program: &str, model: &str) -> Vec<String>`
- `takes_no_effort(program: &str, model: &str) -> bool`
- `fit_effort<'a, T: AsRef<str>>(current: Option<&str>, valid: &'a [T]) -> Option<&'a str>`
- `display_name(id: &str) -> String`
- `split_agy_model(id: &str) -> Option<(&str, &str)>`
- `compose_agy_model(base: &str, effort: &str) -> Option<String>`
- `plan_kind(plan: &str) -> Option<PlanKind>`
- `program_of(account: &str) -> &str`
- `Catalog::load_snapshot(program: &str, config: &Config) -> CatalogSnapshot`
- `Catalog::cached_snapshot(program: &str, config: &Config) -> CatalogSnapshot`
- `Catalog::choices(&self, program: &str, plan: &str) -> Vec<ModelChoice>`
- `Catalog::efforts_for(&self, program: &str, model: &str) -> Vec<String>`
- `Catalog::takes_no_effort(&self, program: &str, model: &str) -> bool`
- Constants: `CATALOG_REFRESH_INTERVAL`, `ALL_EFFORTS`, `UP_TO_XHIGH`, `AGY`, `CLAUDE`, `CODEX_INCLUDED`, `OPENCODE_FREE`

## What It Refuses and Why
- **Refuses models not in the plan**: `plans::refused_on_plan` marks them `Locked` with reason `"not in the Free plan"`. The dropdown shows them but they cannot be selected.
- **Refuses stale refreshes**: `CatalogCache::refresh_result` skips a CLI call if `read_at` is within the last hour (`CATALOG_REFRESH_INTERVAL`).
- **Refuses empty or failed CLI output**: A refresh that returns no models or errors keeps the previous good list (`CatalogCache::current`) and records the error in `CatalogSnapshot::error`.
- **Refuses unknown programs**: `models_for("nobody", "Pro")` returns an empty list; `fallback` returns `Vec::new()` for unknown programs.
- **Refuses malformed model ids**: `model_id` validates that ids contain only ASCII alphanumerics, `-`, `_`, `.`, `/`, `:`, `@`.

## Example Caller
```rust
use roomia_core::{models, adapter::Config};

let config = Config::default();
// Get dropdown rows for a Claude Pro account
let choices = models::models_for("claude2", "Pro");
for choice in &choices {
    println!("{} ({:?}) — {:?}", choice.label, choice.state, choice.tier);
}
// Get efforts for a specific model
let efforts = models::efforts_for("claude", "claude-opus-5-5");
assert_eq!(efforts, vec!["low", "medium", "high", "xhigh", "max"]);
// Pick an effort for an agy model, falling back to medium
let valid = models::efforts_for("agy", "gemini-4-carbon");
let effort = models::fit_effort(Some("xhigh"), &valid); // Some("medium")
```

## Terms a Junior May Not Know
- **Catalog**: A cached snapshot of the model list a CLI reports, stored as JSON on disk.
- **Effort**: A reasoning level (low/medium/high/xhigh/max) passed to models that support it; some providers bake it into the model id.
- **Plan kind**: Whether the account is on a Free or Paid tier, derived from the plan label shown in the UI.
- **Atomic write**: Writing to a temporary file then renaming, so readers never see partial JSON.
- **File lock**: `flock` on a `.lock` file serializes concurrent cache updates across Roomia processes.
