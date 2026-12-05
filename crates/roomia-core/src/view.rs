//! Read modes for room state.

use serde::Serialize;

pub use crate::merge_queue::{MergeQueueView, ParkedMerge, QueueHead};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub enum Mode {
    /// Use disk state without writing, starting child processes or opening sockets.
    ReadOnly,
    /// Reconcile state and run the usual live probes.
    Refresh,
}
