# `quota`

Purpose: one [`Quota`] per account. It holds the account's usage windows, the effective limits,
the plan name and any reader error, and it answers the two questions a call needs: may this call
start, and should the user be asked first? The readers themselves live in the submodules
(`codex`, `claude`, `agy`, `opencode`, `cursor`, `devin`, `copilot`) and are re-exported here.

## The parts

- `Reading` is how much of a window is used: `Exact(f32)`, `Range(f32, f32)`, `Estimate(f32)`,
  `Limited` or `Unknown`. `upper_used` gives the high end (so a range or forecast is judged at its
  worst), `minimum_used` the low end; `Limited` reads as 100 and `Unknown` as none.
- `Window` is one window: `name`, `used`, `resets_at`, `read_at` and optional `credits`. `is_five_hour`
  and `is_weekly` also match family windows such as `5 h Claude` or `Weekly Gemini`; `period`
  turns that into a `Period`. `label` builds the display text, `age` and `short_age` its age, and
  `display_stale` flags a reading older than `DISPLAY_STALE`.
- `Credits` is used and total AI credits, for a window counted in credits (Copilot).
- `Quota` is the account: `agent`, `windows`, `limits`, `plan`, `error`.
- `Limits` and `Limit` (re-exported from the `limits` submodule) are the caps and ask levels. A
  `Limit` carries `cap`, optional `ask`, `key`, the `path` it came from, optional `until` and an
  optional `routing_cap`.
- `LimitReached` is the error a refusal returns.
- Constants: `STALE_READING` (30 minutes), `DISPLAY_STALE` (1 minute), `FIVE_HOUR_PERCENT_PER_MINUTE`
  (a rough 1.0 point per minute) and `GEMINI_HANDOFF_HINT`.

## How it fits together

A reader returns a `Quota` with the plan and error it found. `with_limits(limits)` attaches the
effective `Limits`, adding any window a limit names that the reading lacks (except for agy while it
has windows) and merging their errors. `limit_for(window)` finds the limit that applies to one window; `for_model`
narrows multi-family windows (agy's `5 h Claude` and `5 h Gemini`) to the family of the named
model, falling back to the tightest (lowest remaining) family when the model is unknown.

## The Codex reader and worker logins

Codex writes its quota readings into its session files. Calls with a worker login save theirs in that
login folder, so the reader looks at the account's own `sessions` folder and at the worker login's,
and the newest reading wins. See [worker-folders](worker-folders.md).

## The Devin reader

Devin shows `/usage` only in its interactive screen, so `devin` runs on a pseudo-terminal. It loads
project configuration from the folder it starts in, so it never starts in a workspace. It starts in
`devin-quota-cwd` under roomia's cache folder, which must be a real folder (not a link) and gets
private permissions. Nothing in it is deleted: before a run, a non-empty folder is renamed to
`devin-quota-cwd-old-<id>` beside it and a new one is made. `refresh_devin` and
`refresh_devin_forced` still take a workspace argument, but do not use it.

If the screen mentions trust, roomia types nothing and the read fails with the folder path. The
user can run `devin` in that folder to decide. roomia passes no flag that skips the trust check.

## The order of the main check

`check_gate(forecast, now)` is the entry point, and it runs in this order:

1. `check_caps` first runs `check_reported_caps`, which validates the limits and refuses a cap that
   is already reached or that recent jobs predict reaching. It then checks each window that has a
   limit for a usable reading.
2. `ask_crossing` then returns the first window at or predicted past its ask level, as an
   `AskCrossing` (`window`, `percent`, `details`). A leader's call then waits for the user's
   approval. Cap first, ask second, so a capped window is refused rather than asked about.

`check_limited` is a separate, earlier gate: it refuses when a provider has already said a window
is exhausted, so dispatch can move the work to another agent before it starts. `check_limits` is
`check_caps` with no forecast, for a quick reading check. `lift_limit` rewrites a limited window as
unknown, for a call that goes ahead anyway (OpenCode's preferred model when all rows are down).
`call_warnings` and `weekly_call_warning` only warn: stale 5 h readings, or an estimate or measured
prediction that does not fit under the cap. `display` folds a limit into the window's label.

## What it refuses, and why

- `check_limited` refuses when any window is `Reading::Limited`; for `opencode` it names the
  provider from the window name.
- `check_caps` refuses a window that has a limit when the reading `is unavailable` (unknown or no
  read time), when `read_at` is in the future or at least the max age old (`STALE_READING`, or
  agy's own read interval), or when `resets_at` is at or before now (`predates the window reset`).
  It leaves windows with no configured limit alone.
- `check_reported_caps` refuses when `Limits::validate` reports an invalid limit, or when a cap is
  reached or a forecast would reach it.
- `check_caps` never refuses for staleness of an uncapped window; only capped windows are checked.

## One caller

```rust
fn may_start(
    quota: &Quota,
    forecast: crate::action_cost::QuotaForecast,
    now: chrono::DateTime<chrono::Utc>,
) -> anyhow::Result<Option<AskCrossing>> {
    let asked_first = quota.check_gate(forecast, now)?;
    Ok(asked_first)
}
```
