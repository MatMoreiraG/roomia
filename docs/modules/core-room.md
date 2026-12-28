# Room

## Purpose

This module represents an initialized Roomia room on disk. It handles creating and opening rooms, resolving the workspace path, and provides shared helpers for the board, minutes, costs, sessions, and atomic file writes. It also manages room identity (directory ID and UUID marker) to survive moves and prevent writes to the wrong room after a rename.

## Public Types and Functions

### `CostEntry` struct
One line of `costs.log`:
- `time: DateTime<Utc>`
- `agent: String`
- `account: Option<String>`
- `role: Option<String>`
- `model: Option<String>`
- `effort: Option<Effort>`
- `note: Option<String>`
- `input_tokens`, `cached_tokens`, `output_tokens: u64`
- `seconds: f64`
- `session: String`
- `job: Option<String>`
- `metrics: CallMetrics`
- `session_totals: Option<Usage>`
Method `usage()` returns `Usage` (input, cached, output tokens).

### `Room` struct
An opened room with its verified paths.
Fields (some Linux-only):
- `path: PathBuf` — room directory (holds `.roomia`).
- `workspace: PathBuf` — folder jobs run in (from `room.toml` or room itself).
- `isolated: bool` — true for worktree checkouts.
- `directory: DirectoryId` — Linux directory identity (inode+device).
- `workspace_directory: Option<DirectoryId>` — workspace's directory identity.
- `room_id: Option<RoomId>` — UUID from the room's marker file.

### `RoomFence` struct
Identity a long-lived writer (job runner, leader) checks before each write.
- `directory: Option<DirectoryId>`
- `id: Option<RoomId>`
Method `open(path) -> Result<Option<File>>` — opens the room directory and verifies it still matches the fenced identity. Returns `None` on non-Linux or unfenced. Method `check(path) -> Result<()>` — verifies without returning a handle.

### `RoomMoved` error
Raised when a fenced write detects the room path now names a different directory or UUID. Contains the path and reason (`"is gone"`, `"now names another directory"`, `"now holds another room UUID"`).

### `Room::init(path) -> Result<Self>`
Creates room files at `path`, keeping any that already exist. Writes default `room.toml`, `routing.toml`, `minutes.md`, `board.md`, `costs.log`, `sessions.json`. Creates `deliverables/` directory. Enrolls room identity if possible.

### `Room::init_with_workspace(path, workspace) -> Result<Self>`
Like `init` but records a separate workspace path in `room.toml`.

### `Room::init_from_profile(path, workspace, profile) -> Result<Self>`
Creates a new room from a rendered profile. Refuses if `sessions.json`, `room.toml`, or `routing.toml` already exist (profile never overwrites).

### `Room::locate(explicit, start) -> PathBuf`
Finds the room directory:
- `explicit` path (or its `.roomia` subdirectory if that is initialized).
- Else nearest `.roomia` from `start` upward.
- Else `./room` (legacy).

### `Room::open(path) -> Result<Self>`
Opens an existing room, resolving workspace from `room.toml`. Verifies room identity marker and checks for pending renames on Linux (GNU libc), macOS and Windows.

### `Room::open_located(location) -> Result<Self>`
Opens a room via a `RoomLocation` (from the registry), following a moved workspace if the on-disk setting still points to the recorded location.

### `Room::is_initialized(path) -> bool`
True if `path/sessions.json` exists.

### `Room::ensure_routing_config() -> Result<PathBuf>`
Ensures `routing.toml` and `room.toml` exist (writes commented defaults if missing). Takes the directory lock.

### `Room::path() -> &Path`
Returns the room directory.

### `Room::id() -> Result<Option<RoomId>>`
Reads the room-local marker (enrolled rooms). A copied marker can carry the same ID.

### `Room::fence() -> RoomFence`
Returns a fence with the current directory identity and room ID (reads marker if enrolled after open).

### `Room::open_for_append(name, read) -> Result<File>` (private)
Opens a room file for appending. On Linux, opens relative to the room directory after checking the fence, so a process that opened the room before a move never appends to a new room at the old path.

### `Room::verify_directory() -> Result<()>` (Linux only)
Checks the room directory identity still matches; checks for pending renames.

### `Room::verify_workspace(canonical) -> Result<DirectoryId>` (Linux only)
Checks the workspace directory identity still matches the recorded one.

### `Room::enroll() -> Result<RoomId>`
Records the room's identity and freezes storage keys. Verifies against registry if marker exists.

### `Room::workspace() -> PathBuf`
Returns the workspace folder (jobs run here).

### `Room::in_worktree(workspace) -> Self` (private)
Creates a `Room` for a worktree checkout: same room path, new workspace, `isolated = true`.

### `Room::deliverables() -> PathBuf`
Returns the deliverables folder: `workspace/deliverables` if isolated, else `room/deliverables`.

### `Room::notes_dir() -> Option<&Path>`
Returns the room directory when workspace differs (for vault notes).

### `Room::append_minutes(author, text) -> Result<()>`
Appends a dated entry (`## RFC3339 — author`) to `minutes.md`.

### `Room::recent_minutes(n) -> Result<String>`
Returns the last `n` dated entries, oldest first. Parses `## timestamp — author` headings.

### `Room::read_board() -> Result<String>`
Reads `board.md` as written.

### `Room::write_board(text) -> Result<()>`
Atomically replaces `board.md`.

### `Room::log_cost(entry) -> Result<()>`
Appends a `CostEntry` to `costs.log` under a file lock. Ensures newline separation.

### `Room::costs() -> Result<Vec<CostEntry>>`
Reads all cost entries under a shared lock. Skips corrupt lines (warns once per line).

### `Room::cost_history() -> Result<Vec<CostEntry>>`
Returns cost log with Codex session totals converted to per-call tokens. Tracks baseline per session; subtracts to get delta for each entry.

### `Room::session(agent) -> Option<String>`
Returns the saved session ID for an agent.

### `Room::read_session(agent) -> Result<Option<String>>` (private)
Reads and removes the agent's entry from `sessions.json`.

### `Room::set_session(agent, id) -> Result<()>`
Saves `id` as the session for `agent` under the directory lock (atomic write).

### `Room::sessions() -> Result<BTreeMap<String, String>>`
Returns all saved session IDs keyed by agent name.

### `Room::append(name, text) -> Result<()>` (private)
Appends `text` to a room file under the directory lock.

### `default_routing() -> String` (private)
Returns the commented default `routing.toml` content.

### `workspace_base(room) -> PathBuf`
The folder relative `workspace.path` entries resolve from: the project folder holding `.roomia`, or the room folder itself for rooms not named `.roomia`.

### `resolve_workspace(room, value) -> PathBuf`
Resolves a `workspace.path` value. Absolute paths kept as written (symlinks intact). Relative paths joined to `workspace_base(room)` and normalized.

### `relative_workspace(room, workspace) -> PathBuf`
Expresses `workspace` relative to `workspace_base(room)`. Falls back to absolute when paths share no folder (root alone doesn't count; cross-mount stays absolute).

### `relative_path(base, target) -> PathBuf` (private)
Computes relative path joined with `/` on all platforms. Returns `"."` when equal.

### `normalize_path(path) -> PathBuf` (private)
Removes `.` and `..` components (does not follow symlinks).

### `parse_workspace(text) -> Result<Option<PathBuf>>` (private)
Parses `workspace.path` from `room.toml` (table or legacy key). Rejects empty path.

### `rebase_workspace_config(text, location, before_move) -> Result<Option<String>>` (private)
Rewrites `workspace.path` in `room.toml` after a room/workspace move. Returns `None` if setting already points to the verified workspace.

### `replace_path_setting(item, setting) -> Result<()>` (private)
Replaces a TOML path value preserving formatting.

### `warn_corrupt(path, line, reason)` (private)
Warns once per (path, line) about corrupt records (costs, sessions).

### `atomic_write(path, data) -> Result<()>`
Replaces a file atomically using a temporary file in the same directory. Uses a global counter + PID for the temp name.

### `atomic_write_private(path, data) -> Result<()>` (private)
Like `atomic_write` but creates the temp file mode 0600 (Unix) so it's never visible with wider permissions.

## How They Fit Together

1. `Room::init`/`init_with_workspace`/`init_from_profile` create the room structure and files. `init_files` writes defaults, resolves workspace, writes `room.toml` with relative path, enrolls identity.
2. `Room::open` reads `room.toml`, resolves workspace, verifies identity marker and pending renames.
3. `RoomFence` protects long-lived writers: each write opens the room directory via `open_for_append`, which checks the fence (directory identity + UUID) before returning a handle.
4. `resolve_workspace` / `relative_workspace` / `rebase_workspace_config` keep the workspace setting consistent across moves and between absolute/relative forms.
5. `log_cost`, `costs`, `cost_history` manage the append-only cost log with file locking. `cost_history` post-processes Codex entries to split session totals into per-call deltas.
6. `set_session` / `session` / `sessions` manage the per-agent session map in `sessions.json` under the directory lock.
7. `append_minutes` / `recent_minutes` / `read_board` / `write_board` provide the shared command files.
8. `atomic_write` / `atomic_write_private` are the low-level atomic replace used by all writers.

## What It Refuses and Why

- `init_from_profile` refuses if `sessions.json`, `room.toml`, or `routing.toml` exist (profile only for new rooms).
- `open` refuses if `sessions.json` missing (not initialized).
- `open` refuses on Linux (GNU libc), macOS and Windows if a pending rename is detected for the room's identity.
- `verify_directory` / `verify_workspace` refuse if directory identity changed (room or workspace moved underneath).
- `open_for_append` refuses with `RoomMoved` if the path now names a different directory or UUID.
- `parse_workspace` refuses empty `workspace.path`.
- `rebase_workspace_config` refuses if the setting no longer points to the verified workspace.
- `set_session` / `log_cost` / `append` take the directory lock; concurrent writers serialize.
- `costs` / `cost_history` skip corrupt lines (warn once) but continue reading.

## Example Caller

```rust
// Open or create a room
let room_path = Room::locate(Some(&PathBuf::from("./my-project")), &std::env::current_dir()?);
let room = Room::open(&room_path)?;

// Write a cost entry
room.log_cost(CostEntry {
    time: Utc::now(),
    agent: "codex".into(),
    account: Some("codex1".into()),
    role: Some("junior".into()),
    model: Some("gpt-4".into()),
    effort: Some(Effort::Medium),
    note: None,
    input_tokens: 1000,
    cached_tokens: 100,
    output_tokens: 500,
    seconds: 30.5,
    session: "session-123".into(),
    job: Some("ab12cd".into()),
    metrics: Default::default(),
    session_totals: None,
})?;

// Save a session ID
room.set_session("codex", "thread-456")?;

// Read the board
let board = room.read_board()?;
```
