# Maintainer Guide: `crates/roomia-core/src/quota/opencode.rs`

## Purpose
This module tracks OpenCode quota on two levels: the **account-wide free window** (the free credits OpenCode gives) and **per-provider windows** (each upstream provider like groq, nvidia, openrouter). It learns the free allowance size from observed limit hits, records provider limits from error messages, and estimates daily capacity from successful calls. The quota checker uses this to decide whether a call can proceed, must wait for user approval, or is refused.

## How the Parts Fit Together
- **Cache files**: `opencode-quota.json` (account free window) and `opencode-provider-<NAME>.json` (per-provider) under `~/.cache/roomia/` or `~/.cache/roomia/accounts/<digest>/` when `config.config_dir` is set.
- **`Cache` struct**: Holds `limited_until` (when free credits return), `hit_at` (when the limit was hit), `stats_since` (day the current allowance window started), `tokens_at_hit` (baseline token count at hit), `allowances` (last up to 5 observed allowance sizes in tokens), `allowance_at` (which hit the allowances belong to), `estimate_for_ms` (how long a predicted limit is valid), and `usage` (last `opencode stats` read).
- **`ProviderCache` struct**: Per-provider `limited_at`, `until`, `cleared_at`, `samples` (capacity samples with timestamps), and `handled` (largest successful call seen).
- **Free window flow**: `read_opencode(config, now)` calls `read_live` → `build`. `build` checks `cache.limited_until`; if in the future, the window is `Reading::Limited`. Else if we have `allowances` and a fresh `stats` read, it estimates usage as `(current_tokens - tokens_at_hit) / median(allowances) * 100%`. If stats are stale or missing, it returns an error or `Reading::Unknown`.
- **Provider flow**: `ProviderStatus::for_model(config, model, now)` extracts the provider from the model id (`model_provider`), reads its `ProviderCache`, and returns `ProviderState::{Available, Until, Unavailable}`. `ProviderStatus::quota_for_model` builds a one-window `Quota` naming the provider.
- **Learning**: `record_opencode_limit(config, hit_at, until)` updates `Cache` with the new hit and `estimate_for_ms`. `LimitSample::collect` fetches `opencode stats` for the `stats_since` day and stores the baseline. `record_provider_outcome` on limit records a `CapacitySample` (tokens used that day) and updates `limited_at`/`until`; on success it clears the limit and updates `handled`.
- **Capacity estimation**: `median(samples)` gives the daily capacity. `opencode_providers(config, room, now)` lists providers from the cached model catalog, filters unusable ones (`github-copilot`, `local`), and builds `ProviderStatus` with class (Free/FreeTier/Paid), tokens today, capacity, samples, and zero-cost models.
- **Return time parsing**: `return_time(text, now)` extracts a reset time from error messages: `retry-after: N`, ISO timestamps, `resets at HH:MM`, `try again in 2m30s`, `in 45 seconds`. `out_of_balance(text)` detects "insufficient balance" and returns next midnight.

## Main Flow: Checking Quota Before a Call
1. Caller gets the model's provider via `model_provider(model)`.
2. If provider exists: `ProviderStatus::quota_for_model(config, model, now)` → `Quota` with one window named `"Free (<provider>)"` or `"<class> (<provider>)"`. `check_limited()` on that `Quota` decides.
3. If no provider (Zen models or no prefix): `read_opencode_cached(config, now)` → `Quota` with one window `"Free"`. `check_limited()` uses the learned free allowance.
4. On limit error: `record_provider_outcome(..., limit=Some(until), ...)` (`until` is itself optional) stores the limit.
5. On success: `record_provider_outcome(..., handled=Some(tokens), ...)` clears the limit and updates capacity.

## Public Types and Functions a Maintainer Needs
- `FreeAllowance::{Open, Until(DateTime<Utc>), Unreadable(String)}`
- `ProviderState::{Available, Until(DateTime<Utc>), Unavailable}`
- `ProviderStatus` with fields: `name`, `state`, `class`, `tokens`, `capacity`, `samples`, `zero_cost_models`, `handled`
- `ProviderStatus::tokens_text()`, `capacity_text()`, `availability(now)`, `window(now)`, `briefing_window(now)`
- `ProviderStatus::limit_error(text) -> bool`
- `ProviderStatus::limit_return_time(text, now) -> Option<DateTime<Utc>>`
- `ProviderStatus::for_model(config, model, now) -> Option<ProviderState>`
- `ProviderStatus::quota_for_model(config, model, now) -> Option<Quota>`
- `ProviderStatus::update_notes(room, providers) -> Result<()>`
- `opencode_limited(config, now) -> Result<Option<DateTime<Utc>>>`
- `free_allowance(config, now) -> FreeAllowance`
- `read_opencode(config, now) -> Quota` (live, runs `opencode stats`)
- `read_opencode_cached(config, now) -> Quota` (read-only, uses cached usage)
- `record_opencode_limit(config, hit_at, until) -> Result<Option<LimitSample>>`
- `LimitSample::collect(self, config) -> Result<()>`
- `record_provider_outcome(config, room, agent, model, limit, no_balance, handled, now) -> Result<()>`
- `model_provider(model) -> Option<&str>`
- `return_time(text, now) -> Option<DateTime<Utc>>`
- `out_of_balance(text) -> bool`
- `limit_like(text) -> bool`
- `learn_opencode_providers(config)`
- `opencode_providers(config, room, now) -> Vec<ProviderStatus>`
- `median(allowances) -> Option<f64>`
- Constants: `CACHE`, `SAMPLES`, `UNUSABLE_PROVIDERS`, `PROVIDER_PREFIX`, `PROVIDER_DEFAULT_WAIT`, `CAPACITY_SAMPLES`

## What It Refuses and Why
- **Refuses calls when free window is limited and unreadable**: `opencode_limited` returns `Err` if the cache file is corrupt; `free_allowance` returns `FreeAllowance::Unreadable`. The dispatch check fails closed.
- **Refuses calls when a provider is `Until` (future) or `Unavailable`**: `ProviderState::availability` returns `(false, ...)`.
- **Refuses stale stats for the free window**: `build` requires `read_at` within the current window; if `resets_at` predates `read_at`, it errors.
- **Refuses estimated percentages without a verified sample**: If `allowance_at != hit_at`, `build` returns "OpenCode free allowance unknown: no sample verified for the latest limit hit".
- **Refuses when the estimate window may have reset**: If `now - reset > estimate_for_ms`, it errors "OpenCode free allowance window may have reset".
- **Ignores unusable providers**: `github-copilot` and `local` are filtered out of `opencode_providers`.
- **Ignores Zen models (`opencode/...`) for provider quota**: `model_provider` returns `None`; they fall back to the account free window.
- **Ignores malformed provider names**: `model_provider` validates lowercase, digits, `-`, `_`, `.`, max 64 chars, no leading `.`.

## Example Caller
```rust
use roomia_core::quota::opencode::{
    model_provider, ProviderStatus, read_opencode_cached, record_provider_outcome,
};
use roomia_core::adapter::Config;
use chrono::Utc;

let config = Config::default();
let now = Utc::now();
let model = "nvidia/moonshotai/kimi-k3.1-pro";

// Check provider-specific quota first
if let Some(provider) = model_provider(model) {
    if let Some(quota) = ProviderStatus::quota_for_model(&config, model, now) {
        if quota.check_limited().is_err() {
            println!("Provider {} is limited", provider);
            return;
        }
    }
} else {
    // Zen model or no provider: check account free window
    let quota = read_opencode_cached(&config, now);
    if quota.check_limited().is_err() {
        println!("Account free window is limited");
        return;
    }
}

// ... make the call ...

// On limit error from the CLI:
let limit_time = ProviderStatus::limit_return_time(&error_text, now);
record_provider_outcome(&config, room, "opencode", Some(model), Some(limit_time), false, None, now)?;

// On success:
record_provider_outcome(&config, room, "opencode", Some(model), None, false, Some(tokens_used), now)?;
```

## Terms a Junior May Not Know
- **Provider**: The upstream API service behind an OpenCode model (e.g., groq, nvidia, openrouter). The model id format is `provider/model-name`.
- **Free window**: OpenCode's free tier gives a rolling allowance of tokens; when exhausted, it resets after a cooldown.
- **Capacity sample**: The tokens used in a day when a limit was hit; the median of recent samples estimates the daily allowance.
- **Zen models**: OpenCode's built-in models under the `opencode/` prefix (e.g., `opencode/deepseek-v4.1-flash-free`); they use the account free window, not a provider.
- **Median**: The middle value of a sorted list; used here because it resists outliers better than the mean.
- **Atomic JSON edit**: `edit_json` reads, modifies, and writes the file atomically with a lock.
