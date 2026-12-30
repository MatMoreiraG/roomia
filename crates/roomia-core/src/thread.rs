//! Durable chat threads: the turns of one conversation, kept in order across jobs and restarts,
//! one file each under `<room>/threads/<id>/`.
//!
//! This module only keeps the record; it delivers nothing and runs no agent. Save turns with
//! [`Thread::append`] and read them back with [`Thread::load`]. `queue` tells which turns wait.
//!
//! Files stay readable across versions: fields added later must have a default, fields this
//! version does not know are written back unchanged, and so are authors and delivery states it
//! does not know.

mod cancel;
mod queue;
mod recovery;
mod store;
#[cfg(test)]
mod tests;

use std::fmt;

use anyhow::{Result, ensure};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

pub use store::Appended;

const MAX_THREAD_ID: usize = 64;
const MAX_OPERATION_ID: usize = 128;

/// The stable name of a thread: lowercase letters, digits and `-`, so it is safe as a folder
/// name. A job id is a valid thread id.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ThreadId(String);

/// Chosen by the sender of a turn, once per intent to send: a retry carries the same id and is
/// saved once. Unique within its thread.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct OperationId(String);

/// The position of a turn in its thread, from 1, given by [`Thread::append`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct TurnId(pub u64);

macro_rules! text_id {
    ($name:ident, $what:literal, $valid:expr) => {
        impl $name {
            pub fn new(id: impl Into<String>) -> Result<Self> {
                let id = id.into();
                let valid: fn(&str) -> bool = $valid;
                ensure!(valid(&id), concat!("invalid ", $what, " id {:?}"), id);
                Ok(Self(id))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl TryFrom<String> for $name {
            type Error = anyhow::Error;

            fn try_from(id: String) -> Result<Self> {
                Self::new(id)
            }
        }

        impl From<$name> for String {
            fn from(id: $name) -> Self {
                id.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }
    };
}

text_id!(ThreadId, "thread", |id| !id.is_empty()
    && id.len() <= MAX_THREAD_ID
    && id.bytes().all(|byte| byte.is_ascii_lowercase()
        || byte.is_ascii_digit()
        || byte == b'-'));

text_id!(OperationId, "operation", |id| !id.is_empty()
    && id.len() <= MAX_OPERATION_ID
    && !id.chars().any(char::is_control));

/// An enum saved as a word, keeping the words of later versions.
macro_rules! word_enum {
    ($(#[$doc:meta])* $name:ident { $($(#[$variant_doc:meta])* $variant:ident = $word:literal,)+ }) => {
        $(#[$doc])*
        #[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(from = "String", into = "String")]
        pub enum $name {
            $($(#[$variant_doc])* $variant,)+
            /// A word this version does not know.
            Other(String),
        }

        impl From<String> for $name {
            fn from(word: String) -> Self {
                match word.as_str() {
                    $($word => Self::$variant,)+
                    _ => Self::Other(word),
                }
            }
        }

        impl From<$name> for String {
            fn from(value: $name) -> Self {
                match value {
                    $($name::$variant => $word.to_owned(),)+
                    $name::Other(word) => word,
                }
            }
        }
    };
}

word_enum! {
    /// Who wrote a turn.
    Author {
        Person = "person",
        Leader = "leader",
        /// The agent of the thread's chair.
        Agent = "agent",
        Roomia = "roomia",
    }
}

word_enum! {
    /// How far a turn got towards its reader.
    DeliveryState {
        /// Saved and not yet sent.
        Queued = "queued",
        /// Being sent; no acknowledgement yet.
        Submitting = "submitting",
        /// The receiver has it and has not finished.
        Acknowledged = "acknowledged",
        /// Finished. A reply that only has to be shown is saved in this state.
        Completed = "completed",
        Failed = "failed",
        Cancelled = "cancelled",
        /// It may or may not have arrived, so it must not be sent again on its own.
        Ambiguous = "ambiguous",
    }
}

/// One message of a thread.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    pub id: TurnId,
    pub operation: OperationId,
    pub author: Author,
    #[serde(default)]
    pub text: String,
    pub state: DeliveryState,
    /// Whether the quota check before it is sent also refuses a window that reads 100%, as the
    /// strict check of a fresh call does.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub strict: bool,
    #[serde(default)]
    pub created: DateTime<Utc>,
    /// The job that carries or produced the turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    /// Why it failed or is ambiguous.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Fields of a later version.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A turn to save; the store gives it its [`TurnId`] and time.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewTurn {
    pub operation: OperationId,
    pub author: Author,
    pub text: String,
    pub state: DeliveryState,
    /// See [`Turn::strict`].
    pub strict: bool,
    pub job: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Thread {
    pub id: ThreadId,
    #[serde(default)]
    pub created: DateTime<Utc>,
    /// Oldest first.
    #[serde(default)]
    pub turns: Vec<Turn>,
    /// Fields of a later version.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
    /// Saved turns that could not be read, each with its place in the file.
    #[serde(skip)]
    unreadable: Vec<(usize, Value)>,
}
