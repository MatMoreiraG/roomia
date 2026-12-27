# Leaders

## Purpose

This module tracks the leaders (interactive CLI sessions started by `roomia lead`) running in each room. It writes a record for each run, verifies liveness by start time and a run ID in the process environment, and provides functions to find, signal, and clean up leaders. It also handles session resumption and forking per program capabilities.

## Public Types and Functions

### Constants
- `RUN_VAR` — `"ROOMIA_LEADER_RUN"`; the environment variable carrying the run ID into the CLI.
- `MAX_RECORD_BYTES` — 64 KiB; larger files are not treated as leader records.

### `Record`
One running leader as recorded by `roomia lead`. Fields:
- `room: PathBuf` — canonical room folder.
- `account: String` — the account name passed to `roomia lead`.
- `program: String` — the program (`"claude"`, `"codex"`, etc.).
- `pid: u32` — the CLI's process ID.
- `birth: Option<u64>` — the CLI's start time in clock ticks (`/proc/PID/stat` field 22).
- `wrapper: u32` — the `roomia lead` parent process ID.
- `run: String` — the random run ID (32 hex digits).
- `session: Option<String>` — the program's session ID when known.
- `transcript: Option<PathBuf>` — the session's transcript path (Claude Code).
- `workspace: PathBuf` — the folder the CLI runs in.
- `started: DateTime<Utc>` — when the record was written.
- `resumed: Option<String>` — the session this run resumed, if any.
- `fork: bool` — whether it is a branch of the resumed session.
- `room_id: Option<String>` — the room's identity marker at start (survives moves).

### `Liveness` enum
- `Running` — process exists with matching start time and run ID in environment.
- `Gone` — process exited or PID reused.
- `Unverified(String)` — process matches PID and start time but environment cannot be read (another user, or hidden by the system), or no start time was recorded; never signalled. Windows does not read environments, so a matching start time is `Running` there.

### `Found`
A record with its file path and liveness: `path`, `record`, `liveness`.

### `directory() -> Result<PathBuf>`
Returns the state directory for leader records (`$XDG_STATE_HOME/roomia/leaders/`).

### `record_path(dir, record) -> PathBuf`
Constructs the record's filename: `<room_digest>-<run>.json`.

### `write(dir, record) -> Result<PathBuf>`
Writes the record atomically; creates the directory private (mode 0700) if missing.

### `all_in(dir) -> Vec<Found>`
Reads all JSON records in `dir`, classifies liveness, returns sorted by start time then run ID.

### `running_in(dir) -> BTreeMap<PathBuf, Vec<Found>>`
Returns running leaders (verified or unverified) grouped by room, oldest first. Stale records left in place.

### `running_located(dir, paths) -> BTreeMap<PathBuf, Vec<Found>>`
Like `running_in` but resolves moved rooms via the registry.

### `running_for(dir, room) -> Vec<Found>`
Running leaders for a specific room (canonical path), oldest first.

### `BlockingLeader`
A leader that blocks a managed rename. Fields: `pid`, `wrapper`, `account`, `program`, `run`, `session`, `workspace`, `liveness`.

### `same_room(record, room, room_id, paths) -> bool`
Checks if a record belongs to the room now at `room` by room ID, canonical path, or registry mapping.

### `locate_found(found, room, paths) -> Found`
Updates a found record's room and workspace to their current locations.

### `running_for_located(dir, room, room_id, paths) -> Vec<Found>`
Running leaders for the room now at `room`, including those started before a move, with updated paths.

### `find_run_located(dir, room, room_id, run, paths) -> Option<Found>`
Finds a specific run in the room now at `room`.

### `locate_room(room, room_id, paths) -> Option<RoomLocation>`
Finds where a room is now by recorded path or identity.

### `blocking_for(dir, room, room_id, paths) -> Vec<BlockingLeader>`
Leaders whose processes still run (verified or not) in the room now at `room`. A managed rename refuses to start while this is non-empty.

### `resolve_leader_cwd(room, candidate, paths) -> Result<PathBuf>`
Resolves the working directory for a leader of `room`. Uses the verified workspace binding; maps a candidate folder across old/new workspace roots. Refuses if the configured workspace is not the verified binding.

### `sweep(dir) -> usize`
Removes records whose process is gone. Returns count removed.

### `liveness(record) -> Liveness`
Checks if the record's process still runs (delegates to platform-specific `process::liveness`).

### `birth(pid) -> Option<u64>`
Reads the start time of `pid` for a new record (platform-specific).

### `wait_started(pid, birth, run, limit) -> bool`
Waits up to `limit` for a newly started process to show its run ID in the environment. Returns whether it did.

### `new_run_id() -> String`
Generates a 32-hex-digit random run ID.

### `new_session_uuid() -> String`
Generates a version-4 UUID for programs that take a session ID from the caller.

### `report_session(dir, pid, session, transcript) -> Result<bool>`
Updates the running leader record that is an ancestor of `pid` with a new session ID and transcript (from Claude Code's status line). Also saves the last session. Returns whether the record or history was updated.

### `Activity` enum
- `Busy(String)` — leader appears to be replying (transcript changed < 15 s ago or process tree used ≥ 10% CPU over the sample).
- `Idle(String)` — no evidence of a reply.
- `Unknown(String)` — neither could be read.

### Constants for activity
- `BUSY_CPU_PERCENT` — 10%
- `BUSY_TRANSCRIPT` — 15 seconds

### `activity(record, sample) -> Activity`
Checks transcript age and process-tree CPU usage over `sample` duration. A leader waiting for the model's first token uses little CPU.

### `Grace` struct
Timing for `end`: `hangup` (3 s), `term` (3 s), `kill` (2 s), `children` (3 s).

### `Ended` enum
- `Gone { signals }` — leader exited, no leftovers.
- `LeftOver { signals, processes }` — leader exited, some processes still carry the run ID.

### `LeftoverReason` enum
- `OldLeader` — parent chain reaches the old leader's PID.
- `Other` — carries run ID but parent chain does not reach the old leader.

### `LeftoverProcess` struct
`pid`, `name`, `reason`.

### `end(record, grace) -> Result<Ended>`
Ends a leader: `SIGHUP`, wait, `SIGTERM`, wait, `SIGKILL`, wait. Each signal sent only after verifying the process is still the recorded leader (on Linux, through a pidfd, a handle tied to that one process; on macOS, by reading the start time again right before the signal). On Windows the leader is verified by start time alone and its process tree is ended at once, apart from the room's job runners. Other systems refuse. Processes carrying the run ID get a grace period (`children`), except known clipboard helpers (`wl-copy`, `xclip`, `xsel`).

### `wait_for_leftovers(run, old_leader, wait) -> Vec<LeftoverProcess>`
Waits for processes carrying the run ID after the leader exits, filtering out the current process tree and clipboard helpers.

### `wait_for_leftovers_filtered(run, old_leader, wait, should_wait) -> Vec<LeftoverProcess>`
Waits while `should_wait` returns true for the leftovers found.

### `SessionSupport` struct
Per-program session capabilities: `sets_session_id`, `resume_by_id`, `resume_picker`, `fork_by_id`, `fork_picker`, `checked`. `NONE` constant for unsupported programs.

### `support(program) -> SessionSupport`
Returns the support facts for a program by delegating to its adapter's `LEAD_SESSIONS`.

### `TakeOver` enum
- `ById(String)` — resume/fork this session ID.
- `Picker` — program shows its own session list.
- `No(String)` — not possible, with reason.

### `resume_choice(record) -> TakeOver`
Whether the record's session can be resumed in place (after ending).

### `fork_choice(record) -> TakeOver`
Whether the record's session can be branched while it keeps running.

## How They Fit Together

1. `roomia lead` creates a `Record` with a new run ID, writes it via `write`, and starts the CLI as a child with `ROOMIA_LEADER_RUN` in the environment.
2. `wait_started` confirms the CLI shows the run ID before the parent proceeds.
3. The CLI runs; `report_session` updates the record when the program reports a session change (Claude Code status line).
4. `running_in`, `running_for`, `blocking_for` read records and classify liveness to show running leaders, block renames, or display in the app.
5. `activity` estimates whether a leader is mid-reply (for the app's "busy" indicator).
6. `end` stops a leader gracefully, verifying identity at each signal (on Linux, through a pidfd) so a reused PID cannot be signalled. On Windows it ends the process tree at once, apart from the room's job runners. Leftover processes carrying the run ID are reported.
7. `sweep` removes stale records on the next `roomia lead`.
8. `resume_choice` and `fork_choice` use per-program `SessionSupport` to tell the app what takeover options exist.
9. Room moves: `locate_room`, `running_for_located`, `blocking_for` use the registry to find leaders of a moved room.

## What It Refuses and Why

- `write` refuses if the directory cannot be created private (mode 0700).
- `end` refuses to signal a process that is not verified as the recorded leader (start time + run ID mismatch, or environment unreadable).
- `blocking_for` causes `roomia rooms rename` to refuse while any leader runs in the room.
- `resolve_leader_cwd` refuses if the room's configured workspace is not its verified binding.
- `wait_started` returns `false` if the run ID does not appear within the limit (the record is still written but the parent knows the CLI may not have initialized).
- `resume_choice`/`fork_choice` return `TakeOver::No` when the program does not support the operation.

## Example Caller

```rust
// The app checks for running leaders before a managed rename
let paths = RoomPaths::read();
let blocking = leaders::blocking_for(&leaders_dir, &room_path, room_id.as_deref(), &paths);
if !blocking.is_empty() {
    for leader in blocking {
        eprintln!("Leader {} (pid {}) still running", leader.account, leader.pid);
    }
    return Err("room has running leaders".into());
}

// End a leader the user asked to stop
let found = leaders::find_run_located(&leaders_dir, &room_path, room_id.as_deref(), &run_id, &paths).ok_or_else(|| anyhow::anyhow!("leader not found"))?;
let ended = leaders::end(&found.record, Grace::default())?;
match ended {
    Ended::Gone { signals } => println!("Leader stopped with {}", signals.join(", ")),
    Ended::LeftOver { signals, processes } => {
        println!("Leader stopped with {}", signals.join(", "));
        for p in processes {
            println!("Leftover: {} (pid {}) - {:?}", p.name, p.pid, p.reason);
        }
    }
}
```
