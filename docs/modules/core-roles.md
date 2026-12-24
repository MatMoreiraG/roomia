# Roles

## Purpose

This module defines the three called-agent roles (`intern`, `junior`, `senior`), their fixed capabilities, and how a room's policy and an agent's routing ceiling determine which role a call runs with. It handles the approval flow for roles above the ceiling, the senior role switch, token caps, and legacy key migration.

## Public Types and Functions

### Constants
- `ROOM_DEFAULTS` — the commented default `room.toml` content (includes `[roles] senior = true` on Linux).
- `SENIOR_DEFAULT` — `true` on Linux (where bubblewrap is tested in CI), `false` elsewhere. Windows/macOS stay off until roomwrap passes CI.
- `SENIOR_SWITCH` — `"roles.senior"`; the setting key.
- `CARGO_VERIFICATION_COMMANDS` — `["cargo test", "cargo build", "cargo clippy", "cargo fmt"]`; commands a senior pre-approves.

### `Action` enum
`Edit`, `Commit`, `Push` — actions a role may be granted. Called roles never get `Commit` or `Push`.

### `EditScope` enum
`ReadOnly`, `Deliverables`, `Workspace` — where a role may edit.

### `Role` enum (ordered: `Viewer` < `Contributor` < `Operator`)
- `Viewer` → `"intern"` (alias `"viewer"`)
- `Contributor` → `"junior"` (alias `"contributor"`)
- `Operator` → `"senior"` (alias `"operator"`)
`ALL = [Viewer, Contributor, Operator]`.
Methods:
- `name() -> &'static str` — current name (`intern`, `junior`, `senior`).
- `alias() -> &'static str` — old name.
- `capabilities() -> Capabilities` — fixed capabilities for this role (see below).

### `Capabilities` struct
What a role may do (same for every room and agent):
- `rank: u32` — 0, 1, 2.
- `can: BTreeSet<Action>` — `Edit` for junior/senior; empty for intern.
- `edit_scope: EditScope` — `Deliverables` for intern, `Workspace` for junior/senior.
- `shell: Vec<String>` — `["*"]` for senior (unrestricted), empty otherwise.
- `dependencies: bool` — `true` for junior/senior (can install deps), `false` for intern.
- `protected_paths: Vec<String>` — empty (filled by policy).
- `network: bool` — `true`.
- `delegate: bool` — `false` (called agents cannot delegate).
- `room_writes: bool` — `true` for junior/senior, `false` for intern.
- `session_continue: bool` — `true` for junior/senior, `false` for intern.
- `chairs: bool` — `false`.
- `max_time: Duration` — 15 min (intern), 1 hour (junior/senior).
- `max_effort: Effort` — `Medium` (intern), `Max` (junior/senior).
- `max_tokens: u64` — 120,000 (intern), 300,000 (junior/senior).
- `hard_max_tokens: Option<u64>` — 360,000 (intern), 3,000,000 (junior/senior).

Methods:
- `scope() -> EditScope` — returns `edit_scope` if `can` contains `Edit`, else `ReadOnly`.
- `restrict_to_read_only()` — clears `can`, sets `edit_scope = ReadOnly`, `room_writes = false`, `delegate = false`.
- `unrestricted_shell() -> bool` — `shell == ["*"]`.
- `token_cap() -> u64` — `hard_max_tokens.unwrap_or(max_tokens)`.

### `current_name(name) -> &str`
Normalizes a role name: parses as `Role` (accepts old names), returns current name. Unknown names passed through.

### `canonicalize_routing(routing)`
Mutates a routing TOML table: normalizes `role`, `default_role`, `max_role`, and `roles` array values to current names (`intern`/`junior`/`senior`).

### `canonicalize_room(document)` (private)
Mutates `room.toml`: renames `[roles.viewer]` → `[roles.intern]`, `[roles.contributor]` → `[roles.junior]`, `[roles.operator]` → `[roles.senior]`. Merges duplicate keys. For `senior`, ensures `enabled` key exists.

### `Assignment` struct (private)
An agent's role setting from `routing.toml`:
- `ceiling: Option<Role>` — highest role without asking.
- `key: &'static str` — which key set it (for untrusted-folder warnings).

Methods:
- `ceiling(adapter) -> Role` — returns `ceiling` or `default_role(adapter)`.
- `take(table) -> Result<Self>` — reads `role`, `default_role`, `max_role`, `lock_role` (dropped), `roles` array. Pre-#98 logic: `role = "auto"` with `max_role`/`default_role`; `roles` array takes max of recognized names. Returns ceiling and key.
- `ignored(agent, adapter, out)` — if untrusted folder and ceiling > built-in default, pushes `agent.key` to `out`.

### `default_role(adapter) -> Role`
Built-in ceiling when routing.toml sets none:
- `codex`, `claude`, `cursor`, `devin`, `opencode`, `copilot` → `junior`.
- Others (agy, local) → `intern`.
No agent gets `senior` by default; owner raises it in `routing.toml`. Cursor/Devin cannot turn off shell in headless calls, so every call to them asks until ceiling raised. agy headless can use tools under senior but only in sandbox, so stays at `intern`.

### `senior_capable(adapter) -> bool`
Whether the adapter's CLI can run senior at all (not the default): `codex`, `claude`, `cursor`, `devin`. Others return `false`.

### `Policy` struct
The room's role policy (parsed from `room.toml`):
- `trusted: bool` — whether the workspace folder is trusted.
- `senior: bool` — whether senior is enabled (`[roles] senior`).
- `capabilities: [Capabilities; 3]` — fixed per-role capabilities.
- `protected: Vec<String>` — paths protected from edits (from `[protect] paths`, defaults to `[".env*", "**/.env*"]`).
- `ignored: Vec<String>` — settings ignored because folder is untrusted.
- `obsolete: Vec<String>` — pre-#98 settings that no longer do anything (e.g., `[roles.senior]` tables).

Methods:
- `load(room) -> Result<Self>` — reads `room.toml`, calls `from_table`.
- `from_table(root, trusted) -> Result<Self>` — parses `[roles] senior` (boolean, or `enabled` sub-key). Untrusted folder may turn senior off, never on. Collects obsolete role tables. Parses `[protect] paths`; untrusted folders can only add, not remove defaults. Untrusted folders ignore `[limits]`, `[sandbox] home` (unless `hide-secrets`).
- `capabilities(name) -> Result<&Capabilities>` — parses name as `Role`, returns capabilities.
- `of(role) -> &Capabilities` — by enum.
- `enabled(role) -> bool` — `true` unless `role == Operator && !senior`.
- `ceiling(adapter, assignment) -> Role` — assignment's ceiling if trusted or ≤ built-in; else built-in.
- `default_for(ceiling) -> Role` — ceiling if enabled, else `min(Contributor, ceiling)` (junior while senior off).
- `agent(adapter, assignment) -> Result<AgentRoles>` — computes allowed/approval/disabled roles for an agent. Excludes roles locked by `agent_limits::role_lock`.
- `requested(agent, name) -> Result<Role>` — parses name; refuses if role disabled (outright, no approval).
- `grant(agent, adapter, assignment, requested) -> Result<Grant>` — returns `Grant { role, above }`. `above = Some(ceiling)` when requested > ceiling.
- `resolve(room, agent, adapter, assignment, requested, approved) -> Result<Resolved>` — final role for a call. Checks `approved` when `above` is set. Clones capabilities, sets `delegate = false` for room instances. Builds `Protection` (sandbox). Returns `Resolved`.

### `Grant` struct
- `role: Role` — the role the call gets.
- `above: Option<Role>` — the ceiling when `role > ceiling` (user must approve in app).

### `Resolved` struct
The role a call runs with, plus sandbox protection:
- `name: String` — role name.
- `role: Role`
- `trusted: bool`
- `senior_enabled: bool`
- `capabilities: Capabilities` — possibly modified (e.g., `delegate = false` for instances).
- `protection: Protection` — from `audit::Protection::new`. `keep_read_only` adds paths outside the
  room that the sandbox binds read-only, and the room's `workers` folder is read-only for every role.
  See [worker-folders](worker-folders.md).

Methods:
- `preapproves_cargo() -> bool` — senior with workspace scope and unrestricted shell (Claude asks before cargo; senior edits workspace and builds/tests without asking).
- `room_writable() -> bool` — workspace scope + room_writes + not isolated checkout.
- `check_usage(usage) -> Result<(), HardCapReached>` — weighted tokens vs `token_cap()`. Stops job at limit (`stopped_at_limit`, not `failed`).
- `usage_warning(usage) -> Option<String>` — weighted tokens > `max_tokens`.

### `HardCapReached` error
- `role: String`, `tokens: u64`, `cap: u64`.
Display: `"{role} role hard token cap exceeded: {tokens} > {cap}"`.

### `AgentRoles` struct (serialized for the app)
- `max_role: String` — ceiling name.
- `default_role: String` — role for calls without explicit role.
- `allowed_roles: Vec<String>` — roles ≤ ceiling, enabled, not locked (lowest first).
- `approval_roles: Vec<String>` — roles > ceiling, enabled, not locked.
- `disabled_roles: Vec<String>` — roles turned off in this room.
- `can: BTreeSet<Action>` — actions for the default role.

### `CACHED_TOKEN_DIVISOR` — 10
Cache reads count as 1/10 against role caps.

### `weighted_tokens(usage) -> u64`
Tokens counted against caps: `(input - cached) + ceil(cached / 10) + output`. Rounded up.

### `canonical_owned(name) -> String`
Normalizes a role string to current name if it parses as `Role`; else returns unchanged.

### `valid_name(name) -> bool`
Checks a role name in a job record: non-empty, ≤ 64 chars, alphanumeric/underscore/hyphen, not `"auto"` or `"leader"`.

## How They Fit Together

1. `Policy::load(room)` reads `room.toml`, determines `trusted` (via `trust::is_trusted`), parses `[roles] senior` and `[protect] paths`. Untrusted folders: senior defaults to platform default (can only turn off), protected paths can only be added, `[limits]` and `[sandbox] home` (non-hide-secrets) ignored.
2. `Assignment::take` reads an agent's table in `routing.toml` and computes its `ceiling` (highest role without asking). Legacy keys (`default_role`, `max_role`, `roles`, `lock_role`) supported.
3. `Policy::ceiling` returns the effective ceiling: assignment's ceiling if trusted or ≤ built-in default; else built-in default.
4. `Policy::default_for` returns the role for calls without explicit role: ceiling if enabled, else junior (while senior off).
5. `Policy::grant` checks an explicit role request. If `requested > ceiling`, returns `Grant { role: requested, above: Some(ceiling) }` — the call waits for user approval in the app. If `requested ≤ ceiling`, `above = None`.
6. `Policy::resolve` is the final step: verifies `approved` when `above` is set, builds `Protection` (sandbox mounts), returns `Resolved` with capabilities and protection.
7. `Resolved::check_usage` enforces the hard token cap during the call; `usage_warning` warns at the soft threshold.
8. `canonicalize_routing` / `canonicalize_room` migrate old names (`viewer`/`contributor`/`operator`) to new (`intern`/`junior`/`senior`) on read/write.

## What It Refuses and Why

- `Policy::from_table` refuses non-boolean `roles.senior`.
- Untrusted folder: `roles.senior = true` ignored (added to `ignored`), `[limits]` ignored, `[sandbox] home` (non-hide-secrets) ignored, `[protect] paths` removals ignored.
- `Policy::requested` refuses a disabled role outright with a message saying no approval was asked; do not repeat the call.
- `Policy::resolve` refuses when `above` is set but `approved = false` (user did not approve in app).
- `Assignment::take` refuses unrecognized role names in `role`/`default_role`/`max_role`/`roles` (skips unknown names in `roles` array).
- `Resolved::check_usage` returns `HardCapReached` when weighted tokens exceed `hard_max_tokens` (or `max_tokens`). The job stops at the limit (`stopped_at_limit`), not as a failure.
- `valid_name` rejects `"auto"` and `"leader"` in job records (reserved).

## Example Caller

```rust
// Load room policy
let room = Room::open(&room_path)?;
let policy = Policy::load(&room)?;

// Read agent's assignment from routing.toml
let assignment = Assignment::take(&mut agent_table)?;

// Caller requests "senior" for an opencode agent (ceiling is junior)
let grant = policy.grant("opencode", "opencode", &assignment, Some("senior"))?;
// grant.role = Senior, grant.above = Some(Junior)

// In the dispatch path, after user approves in the app:
let resolved = policy.resolve(
    &room,
    "opencode",
    "opencode",
    &assignment,
    Some("senior"),
    true, // approved
)?;

// During the call, check token usage
resolved.check_usage(current_usage)?; // returns HardCapReached if over cap
```
