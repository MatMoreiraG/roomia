# `roomia-core/src/posture.rs` – Maintainer Overview

## Purpose
The *posture* module decides how the leader should behave based on its quota usage and configuration. It reads the leader’s accounts, evaluates quota windows, and produces a `Posture` struct that drives the briefings and reminders shown to the leader.

## Main Flow
1. **Load configuration** – `Rules::load` (or `load_user`, `load_untrusted`) reads `settings.json` and `room.toml` and merges them.
2. **Collect accounts** – `Setup::leader` finds the account marked as `leader`.
3. **Determine mode** – `leader_mode` inspects the leader’s quota windows, looking for:
   * Stale or expired readings (`stale_minutes`).
   * High usage (`tight_used`).
   * Spare quota near reset (`spare_left`, `spare_within`).
   * Without a reading: `Mode::Balanced` for a free account, otherwise `Mode::Unknown`.
4. **Apply overrides** – If `Rules::mode` forces a mode, it overrides the computed one.
5. **Select agents** – `assess` builds a `Posture` containing:
   * `mode`, `reason`, `advice` (default or user‑provided).
   * `use_first` – accounts that are cheap or have spare quota.
   * `avoid` – accounts that are near limit or have limited providers.
6. **Reminder logic** – `reminder` decides whether to emit a one‑line reminder based on the last shown mode and `Rules::remind_minutes`.
7. **Formatting** – `briefing` creates the multi‑line text shown on connection, including window usage, runtime status, and the `use_first`/`avoid` lists.

## Important Types & Functions
- `enum Mode` – `Conserve`, `Balanced`, `Spend`, `Unknown`; methods `name()`, `hint()`, `advice()`.
- `struct Account` – fields `quota`, `name`, `agents`, `free`, `leader`, `primary`.
- `struct Setup` – holds all accounts, `leader_adapter`, `leader_issue`, cached status structs, and provider information.
- `struct Rules` – configurable thresholds; methods `load`, `load_user`, `load_untrusted`, `apply`, `advice`.
- `struct Posture` – result of assessment; fields `mode`, `reason`, `advice`, `use_first`, `avoid`.
- Functions:
  - `fn leader_adapter(client: &str) -> Option<&'static str>` – maps MCP client names to adapter names.
  - `fn is_free(adapter: &str, plan: Option<&str>, model: Option<&str>) -> bool`
  - `fn assess(setup: &Setup, rules: &Rules, now: DateTime<Utc>) -> Posture`
  - `fn reminder(posture: &Posture, shown: Option<(Mode, DateTime<Utc>)>, rules: &Rules, now: DateTime<Utc>) -> Option<String>`
  - `fn reset_time(reset: DateTime<Utc>, now: DateTime<Utc>) -> String`
  - `fn reset_time_in<Tz>(reset: DateTime<Utc>, now: DateTime<Utc>, zone: &Tz) -> String`
  - `fn briefing(setup: &Setup, posture: &Posture, rules: &Rules, now: DateTime<Utc>) -> String`

## What It Refuses & Why
The module never fails on bad settings. It keeps the value it had:
- **Unknown mode name**: ignored, so a typo does not clear a forced mode. `auto` clears it.
- **Percentages outside 0 to 100**: ignored.
- **Untrusted room**: `Rules::load_untrusted` keeps the room's numbers but not its advice texts, because the room's author wrote them.
- **Stale, expired or missing readings**: when no window has a usable reading, the mode is `Mode::Unknown` and the reason says which reading is missing. A window older than `stale_minutes` counts as stale.

## Example Caller
```rust
fn show(setup: &Setup, home: &Path, room: &Path) {
    let rules = Rules::load(Some(home), room);
    let now = Utc::now();
    let posture = assess(setup, &rules, now);
    println!("{}", briefing(setup, &posture, &rules, now));
    if let Some(line) = reminder(&posture, None, &rules, now) {
        println!("{line}");
    }
}
```
