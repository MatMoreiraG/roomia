# Room Format Documentation

This document describes the file format for room directories in Sala.

## Required Files

### `minutes.md`
- **Required**: Yes
- **Purpose**: Meeting minutes and discussion notes
- **Format**: Markdown file documenting meeting outcomes

### `board.md`
- **Required**: Yes
- **Purpose**: Room board with goals, tasks, and notes
- **Format**: Markdown file with board content

### `costs.log`
- **Required**: Yes
- **Purpose**: Cost tracking log
- **Format**: Line-based log file with cost entries

### `sessions.json`
- **Required**: Yes
- **Purpose**: Session metadata and configuration
- **Format**: JSON file with session data structure

### `routing.toml`
- **Required**: Yes
- **Purpose**: Routing configuration
- **Format**: TOML file with routing settings

### `room.toml`
- **Required**: Yes
- **Purpose**: Room metadata and configuration
- **Format**: TOML file with room settings

#### Quick checks under `[tests]`

```toml
[tests]
quick = [
    "cargo fmt --check",
    { folder = "app", command = "cargo fmt --check" },
]
quick_timeout = "120s"
command = "cargo test --workspace"
```

`quick` is an optional ordered list of shell commands. A string runs from the checkout
root. A table supplies a `command` and an optional checkout-relative `folder`.
`quick_timeout` sets the per-command limit and defaults to 120 seconds.

Roomia runs these checks on the sealed job checkout when the job is ready to enter the
merge queue, then on the merge candidate before the normal tests. A failure on the job
checkout leaves the job out of the queue and uses the usual `[check]` fix-round and
failure digest when enabled. Roomia logs a timeout or missing program on the job checkout
and lets the candidate decide. A final failure on the candidate skips the remaining quick
checks and normal test commands.

Quick checks use the merge tests' trust, sandbox, memory and pressure limits, cancellation,
retry and logging settings. Checks before queuing do not wait for a merge gate slot. With
admission enabled, up to two pre-queue runs can hold their own slots at once. The candidate's
quick checks and normal tests share one merge gate slot. Quick checks also run for
documentation changes that skip normal tests through `[merge] skip_docs_tests`. Passing
quick checks alone leaves a merge unverified when the normal test plan is empty. Omit
`quick` or set it to `[]` to keep the normal merge gate.

## Deliverables Directory

### `deliverables/`
- **Required**: Yes
- **Purpose**: Contains project deliverables and outputs
- **Format**: Directory structure for organized outputs

## Worker Folders

### `workers/<name>/`
- Required: No
- Purpose: What a called Claude or Codex agent runs with. Used only in a trusted room, and read-only
  for called agents in the sandbox. roomia may create an empty `workers/` before a call that can
  write in the room.
- Format: See [worker-folders](worker-folders.md)

## References

- Room initialization: `crates/roomia-core/src/room.rs` (lines 1-513)
- File validation and structure enforced by room initialization logic
