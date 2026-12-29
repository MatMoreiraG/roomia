//! Journaled moves of a workspace and its enrolled rooms.

use roomia_platform::fs::FileLock as _;
use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Write},
    path::{Component, Path, PathBuf},
    thread,
    time::{Duration, Instant},
};

use super::ConfigEdit;
use super::{
    RoomLocation, WorkspaceOwner, WorkspaceSlot, WorkspaceSlots, directory_at,
    path_config::prepare_edit, read_marker, workspace_key_unfenced, workspace_slots_path,
};
use crate::{
    jobs, merge_queue, registry,
    room::{self, Room},
    room_identity::{Binding, DirectoryId, RoomId},
    route,
    state::{self, UnlockOnDrop},
    trust,
    workspace::{self, describe_workspace_holders, git_command, rename as worktree_rename},
};
use anyhow::{Context, Result, bail, ensure};
#[cfg(unix)]
use nix::unistd::{AccessFlags, access};
use serde::{Deserialize, Serialize};

const VERSION: u32 = 4;

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Prepared,
    Ready,
    Moved,
    Committed,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Checkpoint {
    Intent,
    Marked,
    RoomKeyReserved,
    WorkspaceBound,
    PeerKeyReserved(usize),
    TrustRevoked,
    Renamed,
    Moved,
    WorktreeFileRepaired(usize),
    WorktreesVerified,
    TrustTransferred,
    RegistryPublished,
    PeerRegistryPublished(usize),
    Published,
    PeerPublished(usize),
    Committed,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u32,
    operation: String,
    phase: Phase,
    before: Binding,
    target: PathBuf,
    parent: DirectoryId,
    #[serde(default)]
    transfer_trust: Option<bool>,
    #[serde(default)]
    worktrees: Option<worktree_rename::Repair>,
    #[serde(default)]
    shared: Option<SharedRepair>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    participant: Option<serde_json::Value>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct SharedRepair {
    workspace_key: String,
    room_key: String,
    // Reserve all room keys, publish these workspace slots, and revoke source trust
    // before the move. After the move, apply room repairs and publish their bindings
    // in UUID order while the journal still fences the entire workspace.
    workspace: WorkspaceRepair,
    peers: Vec<PeerRepair>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PeerRepair {
    before: Binding,
    room_key: String,
    worktrees: worktree_rename::Repair,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceRepair {
    source: Option<WorkspaceSlot>,
    target: Option<WorkspaceSlot>,
}

mod files;
mod guards;
mod model;
mod rename;
mod replay;
mod store;

use files::{
    create_directory, directory_has_entries, occupied, open_directory, open_lock_file,
    read_marker_value, sync_parent, try_lock, write_journal, write_synced,
};
use guards::{
    check_git, check_supported, guard_members, hold_leases, holder_processes, matches_workspace,
    source_trust, verify_room, workspace_config_edit,
};
pub(crate) use model::FileEdit;
use model::Member;
pub use model::RenameOutcome;
use rename::read_journal;
pub use rename::{RenameParticipant, recover_rename, recover_rename_with, rename, rename_with};
#[cfg(test)]
#[cfg(unix)]
use rename::{recover, start};
use replay::{finish, replay, verify_members};
use store::Store;
pub(super) use store::{check_pending, check_workspace_key_pending, check_workspace_pending};

#[cfg(test)]
#[cfg(unix)]
mod tests;
