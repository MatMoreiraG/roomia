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
