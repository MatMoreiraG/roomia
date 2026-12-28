# roomia-core/src/route.rs — Maintainer Documentation

## Purpose

This module decides which agent runs a task. It reads `routing.toml`, ranks installed agents by tier fit, quota headroom, weight and user preference, and returns a `Decision` with the chosen agent, model and a human-readable reason.

## How Parts Fit Together

- `Tier` classifies tasks as `Light`, `Medium`, `Heavy`. `infer_tier` scans the task text for keywords (design, security, debug race, etc.) and defaults to `Light`.
- `Settings` loads `routing.toml` (or built-in defaults) into a map of agent name → `Strength`. `Strength` holds the parsed row: adapter, tiers, routes, weight, enabled, role, sandbox, limits, model restrictions, local backend settings, call overrides (timeout, sessions, prompt), chairs, config_dir, and more.
- `Quota` readings (from `roomia quota`) arrive ordered by user preference. `route` filters agents by tier, `routes` kind, enabled flag, and local availability, then checks each agent's quota caps via `quota.check_caps`.
- Candidates are scored by: class (preferred > normal > demoted), weight (higher first), weekly headroom per day (higher first; unknown paid = -1, free = +inf), 5-hour headroom points/hour (higher first), and preference order.
- `Decision` contains the chosen agent, model, reason string, all ranked `Candidate`s, and any `skipped` agents with reasons.

## Main Flow (route)

1. Validate `kind` if given.
2. Determine effective tier: explicit > kind-none? inferred : inferred.
3. Build candidates from `quotas` in preference order:
   - Skip disabled, tier-mismatch, kind-mismatch, unavailable local.
   - Take no model, except for the local adapter, which gets its built-in one.
   - Skip if quota caps exceeded (`check_caps`).
   - Compute weekly headroom, 5-hour headroom, pace (Copilot), preferred/demoted flags.
4. Sort candidates by the scoring rules above.
5. Pick first candidate; build reason string comparing to runner-up.
6. Return `Decision` or error if none eligible.

## Public Types & Functions Maintainers Need

- `Tier` — `Light | Medium | Heavy`; `FromStr` accepts "light"/"junior", "medium", "heavy"/"senior".
- `LocalBackend` — `Llamacpp | Lmstudio`.
- `LocalPower` — `BatteryPauses | Always`.
- `Settings` — `load(room)`, `parse_at(text, room)`, `agents()`, `ranking(agent)`, `routes(agent)`, `adapter(agent)`, `config_dir(agent)`, `account_limits(...)`, `label(agent)`, `copilot()`, `default_model(agent, general)`, `models(agent)`, `icon(agent)`, `chairs(agent)`, `local_backend()`, `local_url()`, `local_power()`, `args(agent)`, `allow_connected_apps(agent)`, `effort(agent)`, `call_limits(agent, policy)`, `call_prompt(agent, policy)`, `call_sessions(agent, policy)`, `sandbox_mode(agent, trusted)` (`pub(crate)`), `sandbox_fingerprint(agent)` (`pub(crate)`), `agent_roles(agent, policy)`, `authorize_role(policy, agent, adapter, requested)`, `validate_call_role(policy, agent, requested)`, `resolve_adapter_role(room, policy, agent, adapter, requested, approved)` (`pub(crate)`), `ignored_settings(room, roles)`, `role_access(agent, room, policy, role)` (`pub(crate)`), `workspace_access(agent, room)`.
- `Candidate` — `agent`, `model`, `weight`, `headroom_per_day`, `five_hour`, `free`, `pace_credits_per_day`, `preferred`, `demoted`, `preference`.
- `FiveHourHeadroom` — `points_left`, `seconds_until_reset`.
- `Decision` — `agent`, `model`, `reason`, `ranked`, `skipped`; `shown(names)`.
- `route(task, tier, kind, quotas, settings, now, local_available)` → `Result<Decision>`.
- `Decision::with_defaults(settings, policy, general)` → adds role limits and the user's local model to the candidates.
- `infer_tier(task)` → `Tier`.
- `is_large_task(task)` → `bool` (≥500 chars or ≥6 non-empty lines).
- `valid_kind(kind)` → `bool` (lowercase, digits, -, _, ≤32 chars).
- `valid_agent_name(name)` → `bool` (lowercase, digits, -, not "auto", ≤32 chars).
- `resolve_config_dir(room, dir)` → `Result<PathBuf>` (expands ~, canonicalizes, checks overlaps).
- `rebase_config_dirs(text, location, before_move)` (`pub(crate)`) → `Result<Option<String>>` (rewrites config_dir paths when room moves).
- `register_instance(room, name, adapter, dir, label)` → `Result<()>`.
- `unlink_instance(room, name)` → `Result<bool>`.
- `NO_AGENTS_INSTALLED` — error string.

## What It Refuses & Why

- Unknown adapter in `routing.toml` → parse error.
- Built-in agent name with different `adapter` → "built-in agent must use its own adapter".
- Invalid agent name or `config_dir` overlapping another instance or protected paths (~/.claude, ~/.codex, ~/.config/roomia/accounts).
- `limits.<window>` not supported by adapter or not 0-100/"none".
- `chairs = 0` → "chairs must be positive".
- `models = ["any"]` ignored; empty models list rejected.
- `args` containing NUL byte rejected.
- `config_dir` crossing symlinks with `..` during move → error.
- No eligible agent for tier/kind → detailed error (quota, kind not listed, no installed CLI).

## Example Caller

```rust
use roomia_core::route::{route, Tier, Settings};
use roomia_core::quota::Quota;
use chrono::Utc;
use std::path::Path;

let room = Path::new("/path/to/room");
let settings = Settings::load(room)?;
let quotas: Vec<Quota> = roomia_core::quota::read_all(room)?; // user-preference order
let decision = route(
    "Add authentication to the API",
    None,           // tier inferred
    None,           // no kind filter
    &quotas,
    &settings,
    Utc::now(),
    || true,        // local available
)?;
println!("Chosen: {} ({})", decision.agent, decision.reason);
```