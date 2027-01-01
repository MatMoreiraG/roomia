//! The plugin activity log (docs/plugin-design.md section 7): one hash-chained JSONL file per
//! plugin, rotated into segments, guarded against a cut tail by `ID.head` and by the shared
//! `anchors.jsonl` chain.
//!
//! The broker owns a [`Writer`] per plugin and one [`Anchors`]. The CLI calls [`show`],
//! [`verify`], [`verify_all`] and [`export`]; this crate prints nothing.

mod anchors;
mod clock;
mod files;
mod frames;
mod query;
mod record;
mod verify;
#[cfg(test)]
mod week;
mod writer;

pub use anchors::{Anchor, Anchors, anchors_genesis};
pub use clock::Uptime;
pub use files::{
    ANCHORS_FILE, DEFAULT_MAX_SEGMENT_BYTES, Head, HeadState, LogError, accept_times, anchors_path,
    check_id, current_path, default_dir, head_path, read_head, segment_path, segments,
    untrusted_time,
};
pub use frames::{Frame, FrameMerger, RENDER_CALL, frame_digest};
pub use query::{Exported, Filter, Shown, export, format_record, show};
pub use record::{Decision, Entry, Kind, Record, chain_hash, format_time, genesis, sha256_hex};
pub use verify::{Checked, Note, Reason, Status, VerifyReport, verify, verify_all, verify_export};
pub use writer::{
    ANCHOR_CALL, CLOCK_CALL, Options, Plugin, RECOVER_CALL, Recovery, UNCLEAN_EXIT, UNTRUSTED_TIME,
    Writer,
};
