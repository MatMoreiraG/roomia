//! Session-bound wake watcher core and durable delivery records under `<room state>/wake/`.
//!
//! A [`Registration`] binds a room mailbox recipient to one launched client instance: program, exact provider session
//! id (`None` when not exposed, never a guess at newest), monotonic launch generation, opaque adapter endpoint and
//! [`WakeClass`]. [`Registry`] persists registrations atomically in `<room state>/wake/registry.json`, rejects older
//! or revoked generations and marks a launch revoked when it stops.
//!
//! [`plan`] is pure: given `now`, mailbox [`Watermark`], [`Registry`] and [`DeliveryRecord`]s, it reconciles
//! consumed, coalesced, expired and newly pending records and returns deliveries to attempt now. Claude Code
//! (`"claude"`) is never delivered to here (`roomia mcp --claude-channel` owns its notices). [`Watcher::tick`]
//! persists pre-dispatch records to `<room state>/wake/deliveries.json` before any [`Transport`], then outcomes.

use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
    process::{Command, ExitStatus, Stdio},
    sync::{Arc, Mutex, PoisonError, mpsc},
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use chrono::{DateTime, TimeDelta, Utc};
use roomia_platform::{
    fs::FileLock as _,
    process::{GroupChild, Stop, spawn_group},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{
    leader_mail,
    leaders::{WakeClass, wake_class},
    mailbox::Watermark,
    room::atomic_write_private,
    state::UnlockOnDrop,
};

/// Default mailbox participant woken for room events.
pub const LEADER_RECIPIENT: &str = "leader";

/// Fixed single-line wake prompt sent to persistent sessions. Never carries mail content.
pub const WAKE_TEXT: &str = "Mail is waiting in the leader mailbox; run readmail.";

/// Maximum number of retries after the initial delivery attempt.
pub const MAX_RETRIES: u32 = 3;

/// Retry backoff intervals in seconds for retries 1, 2 and 3.
pub const BACKOFF_SECONDS: [u64; 3] = [5, 30, 120];

/// How long an accepted wake that will not be re-sent (its retries are used up, or its program
/// takes each notice once, see [`accepted_is_final`]) may stay unacknowledged before it stops
/// holding back the wake for newer mail. Long, because the accepted notice only runs after the
/// client's current turn.
pub const ACCEPTED_ONCE_WAIT_SECONDS: u64 = 30 * 60;

/// How long a wake stays held after the leader was last seen listening for mail: the listener
/// drops its lock when mail arrives, a moment before the leader reads that mail.
pub const LISTENING_GRACE_SECONDS: u64 = 30;

/// How often [`run_bounded`] polls its child.
const CHILD_POLL: Duration = Duration::from_millis(20);

/// How long [`run_bounded`] waits for a killed child to be reaped, and for the pipes of an ended
/// child to reach EOF.
const CHILD_DRAIN_WAIT: Duration = Duration::from_secs(1);

const SCHEMA_VERSION: u32 = 1;
const REGISTRY_FILE: &str = "registry.json";
const DELIVERIES_FILE: &str = "deliveries.json";

/// Folder under `<room state>` holding wake registrations and durable delivery records.
pub fn dir(room: &Path) -> PathBuf {
    room.join("wake")
}

/// Path of the persisted wake registration file in `room`.
pub fn registry_path(room: &Path) -> PathBuf {
    dir(room).join(REGISTRY_FILE)
}

/// Path of the persisted wake delivery records file in `room`.
pub fn records_path(room: &Path) -> PathBuf {
    dir(room).join(DELIVERIES_FILE)
}

/// One session-bound wake target registered for a room participant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Registration {
    /// Room state directory path.
    pub room: PathBuf,
    /// Mailbox participant name (such as [`LEADER_RECIPIENT`]).
    pub recipient: String,
    /// Client program name (`"codex"`, `"opencode"`, `"claude"`, ...).
    pub program: String,
    /// Exact provider session id bound to this launch, or `None` when none exists.
    /// Never resolved by selecting the newest session from a provider store.
    #[serde(default)]
    pub session_id: Option<String>,
    /// Monotonic launch generation assigned when the leader session started.
    pub generation: u64,
    /// Opaque adapter-specific address or handle text.
    pub endpoint: String,
    /// Wake delivery class of `program`.
    pub class: WakeClass,
    /// The `CODEX_HOME` a Codex leader was started with. `None` for other programs, for a leader
    /// on the CLI's default folder, and in files written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_home: Option<PathBuf>,
}

impl Registration {
    /// Builds a registration deriving `class` from [`wake_class`] for `program`.
    pub fn new(
        room: impl Into<PathBuf>,
        recipient: impl Into<String>,
        program: impl Into<String>,
        session_id: Option<String>,
        generation: u64,
        endpoint: impl Into<String>,
    ) -> Self {
        let program = program.into();
        let class = wake_class(&program);
        Self {
            room: room.into(),
            recipient: recipient.into(),
            program,
            session_id,
            generation,
            endpoint: endpoint.into(),
            class,
            codex_home: None,
        }
    }
}

/// Stored registration together with whether its launch generation has been revoked.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryEntry {
    pub registration: Registration,
    pub revoked: bool,
}

/// Reason a [`Registry::register`] call was refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RegistrationError {
    /// The registration's generation is older than the stored generation.
    StaleGeneration { attempted: u64, stored: u64 },
    /// The registration's generation was already revoked.
    RevokedGeneration { generation: u64 },
    /// The registration names a room other than the registry's room.
    RoomMismatch { expected: PathBuf, actual: PathBuf },
    /// Reading or atomically persisting the registry failed.
    Persist(String),
}

impl fmt::Display for RegistrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleGeneration { attempted, stored } => write!(
                f,
                "stale wake registration generation {attempted} (stored generation is {stored})"
            ),
            Self::RevokedGeneration { generation } => write!(
                f,
                "wake registration generation {generation} has already been revoked"
            ),
            Self::RoomMismatch { expected, actual } => write!(
                f,
                "wake registration room {} does not match registry room {}",
                actual.display(),
                expected.display()
            ),
            Self::Persist(reason) => write!(f, "failed to persist wake registry: {reason}"),
        }
    }
}

impl std::error::Error for RegistrationError {}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct RegistryData {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    highest_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    revoked_generations: BTreeSet<u64>,
    #[serde(default)]
    entries: BTreeMap<String, RegistryEntry>,
}

fn default_version() -> u32 {
    SCHEMA_VERSION
}

impl RegistryData {
    fn apply_register(
        &mut self,
        registration: Registration,
    ) -> std::result::Result<(), RegistrationError> {
        if let Some(stored) = self.highest_generation
            && registration.generation < stored
        {
            return Err(RegistrationError::StaleGeneration {
                attempted: registration.generation,
                stored,
            });
        }
        if let Some(existing) = self.entries.get(&registration.recipient)
            && registration.generation < existing.registration.generation
        {
            return Err(RegistrationError::StaleGeneration {
                attempted: registration.generation,
                stored: existing.registration.generation,
            });
        }
        if self.revoked_generations.contains(&registration.generation) {
            return Err(RegistrationError::RevokedGeneration {
                generation: registration.generation,
            });
        }
        let next_highest = self
            .highest_generation
            .map_or(registration.generation, |stored| {
                stored.max(registration.generation)
            });
        self.highest_generation = Some(next_highest);
        self.prune_revoked();
        self.entries.insert(
            registration.recipient.clone(),
            RegistryEntry {
                registration,
                revoked: false,
            },
        );
        Ok(())
    }

    fn apply_revoke(&mut self, generation: u64) -> bool {
        let next_highest = self
            .highest_generation
            .map_or(generation, |stored| stored.max(generation));
        self.highest_generation = Some(next_highest);
        self.revoked_generations.insert(generation);
        let mut changed = false;
        for entry in self.entries.values_mut() {
            if entry.registration.generation == generation && !entry.revoked {
                entry.revoked = true;
                changed = true;
            }
        }
        self.prune_revoked();
        changed
    }

    fn prune_revoked(&mut self) {
        // Any generation strictly below `highest_generation` is already rejected by the
        // stale-generation check, so only revoked generations at or above `highest_generation`
        // need to stay in `revoked_generations`.
        if let Some(highest) = self.highest_generation {
            self.revoked_generations
                .retain(|&generation| generation >= highest);
        }
    }
}

/// Wake target registry for one room, optionally backed by `<room state>/wake/registry.json`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Registry {
    room: PathBuf,
    persisted: bool,
    data: RegistryData,
}

impl Registry {
    /// Creates an empty in-memory registry for `room` that does not write to disk.
    pub fn in_memory(room: impl Into<PathBuf>) -> Self {
        Self {
            room: room.into(),
            persisted: false,
            data: RegistryData {
                version: SCHEMA_VERSION,
                ..RegistryData::default()
            },
        }
    }

    /// Loads the persisted registry from `<room>/wake/registry.json`. If no file exists yet,
    /// returns an empty registry bound to `room` without creating directories on disk.
    pub fn load(room: impl AsRef<Path>) -> Result<Self> {
        let room = room.as_ref().to_path_buf();
        let data = read_registry_data(&room)?;
        Ok(Self {
            room,
            persisted: true,
            data,
        })
    }

    /// Reloads the registry state from disk. No-op for an [`in_memory`](Self::in_memory) registry.
    pub fn reload(&mut self) -> Result<()> {
        if self.persisted {
            self.data = read_registry_data(&self.room)?;
        }
        Ok(())
    }

    /// Room state path owned by this registry.
    pub fn room(&self) -> &Path {
        &self.room
    }

    /// Highest launch generation ever registered or revoked in this room.
    pub fn highest_generation(&self) -> Option<u64> {
        self.data.highest_generation
    }

    /// Entry stored for `recipient`, even if revoked.
    pub fn get(&self, recipient: &str) -> Option<&RegistryEntry> {
        self.data.entries.get(recipient)
    }

    /// Active (non-revoked) registration for `recipient`.
    pub fn active(&self, recipient: &str) -> Option<&Registration> {
        self.get(recipient)
            .filter(|entry| !entry.revoked)
            .map(|entry| &entry.registration)
    }

    /// Iterates all stored entries in deterministic recipient order.
    pub fn entries(&self) -> impl Iterator<Item = &RegistryEntry> {
        self.data.entries.values()
    }

    /// Registers `registration`, rejecting an older or already-revoked launch generation and
    /// atomically persisting the updated JSON when disk-backed.
    pub fn register(
        &mut self,
        registration: Registration,
    ) -> std::result::Result<(), RegistrationError> {
        if !same_path(&registration.room, &self.room) {
            return Err(RegistrationError::RoomMismatch {
                expected: self.room.clone(),
                actual: registration.room,
            });
        }
        if !self.persisted {
            return self.data.apply_register(registration);
        }
        let _lock = lock_wake_dir(&self.room)
            .map_err(|error| RegistrationError::Persist(format!("{error:#}")))?;
        let mut latest = read_registry_data(&self.room)
            .map_err(|error| RegistrationError::Persist(format!("{error:#}")))?;
        latest.apply_register(registration)?;
        write_registry_data(&self.room, &latest)
            .map_err(|error| RegistrationError::Persist(format!("{error:#}")))?;
        self.data = latest;
        Ok(())
    }

    /// Marks any registration at `generation` revoked, advances the generation floor to at least
    /// `generation`, and atomically persists the registry when disk-backed. Returns `true` if an
    /// active registration was newly revoked.
    pub fn revoke(&mut self, generation: u64) -> Result<bool> {
        if !self.persisted {
            return Ok(self.data.apply_revoke(generation));
        }
        let _lock = lock_wake_dir(&self.room)?;
        let mut latest = read_registry_data(&self.room)?;
        let changed = latest.apply_revoke(generation);
        write_registry_data(&self.room, &latest)?;
        self.data = latest;
        Ok(changed)
    }
}

/// Composite key uniquely identifying one wake delivery obligation.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct DeliveryKey {
    pub room: PathBuf,
    pub recipient: String,
    pub program: String,
    #[serde(default)]
    pub session_id: Option<String>,
    pub watermark: u64,
}

impl DeliveryKey {
    /// Builds the delivery key for `registration` at mailbox sequence `watermark`.
    pub fn for_registration(registration: &Registration, watermark: u64) -> Self {
        Self {
            room: registration.room.clone(),
            recipient: registration.recipient.clone(),
            program: registration.program.clone(),
            session_id: registration.session_id.clone(),
            watermark,
        }
    }

    /// Deterministic stable SHA-256 hex identifier derived from this key.
    pub fn delivery_id(&self) -> String {
        delivery_id(self)
    }

    fn matches_registration(&self, registration: &Registration) -> bool {
        same_path(&self.room, &registration.room)
            && self.recipient == registration.recipient
            && self.program == registration.program
            && self.session_id == registration.session_id
    }
}

/// Computes a deterministic, collision-resistant hex identifier from `key` using length-prefixed
/// SHA-256 hashing.
pub fn delivery_id(key: &DeliveryKey) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"roomia-wake-delivery-v1\0");

    let room_bytes = key.room.as_os_str().as_encoded_bytes();
    hasher.update((room_bytes.len() as u64).to_le_bytes());
    hasher.update(room_bytes);

    hasher.update((key.recipient.len() as u64).to_le_bytes());
    hasher.update(key.recipient.as_bytes());

    hasher.update((key.program.len() as u64).to_le_bytes());
    hasher.update(key.program.as_bytes());

    match &key.session_id {
        Some(session) => {
            hasher.update([1u8]);
            hasher.update((session.len() as u64).to_le_bytes());
            hasher.update(session.as_bytes());
        }
        None => {
            hasher.update([0u8]);
        }
    }

    hasher.update(key.watermark.to_le_bytes());
    format!("{:x}", hasher.finalize())
}

/// State of a [`DeliveryRecord`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    Pending,
    Accepted,
    Consumed,
    Failed,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Durable record of wake delivery attempts for one [`DeliveryKey`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryRecord {
    pub key: DeliveryKey,
    pub delivery_id: String,
    pub state: DeliveryState,
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_attempt_at: Option<DateTime<Utc>>,
    /// Mailbox `acknowledged` sequence observed when this record entered `Accepted`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accepted_acknowledged: Option<u64>,
    /// True when the last attempt returned [`Error::Ambiguous`], meaning the wake may already be
    /// in flight and should wait for backoff or acknowledgement before sending again (never sent
    /// again for a program in [`accepted_is_final`]).
    #[serde(default, skip_serializing_if = "is_false")]
    pub ambiguous: bool,
    /// Launch generation of the registration the last attempt was made for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    /// True once any attempt was accepted or returned [`Error::Ambiguous`]: the client may hold
    /// the notice, so a later launch must not start this delivery over.
    #[serde(default, skip_serializing_if = "is_false")]
    pub maybe_sent: bool,
}

impl DeliveryRecord {
    /// Creates a fresh `Pending` record with zero attempts and its deterministic `delivery_id`.
    pub fn new_pending(key: DeliveryKey) -> Self {
        let id = delivery_id(&key);
        Self {
            key,
            delivery_id: id,
            state: DeliveryState::Pending,
            attempts: 0,
            last_error: None,
            last_attempt_at: None,
            accepted_acknowledged: None,
            ambiguous: false,
            generation: None,
            maybe_sent: false,
        }
    }
}

/// One wake dispatch planned for immediate execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlannedDelivery {
    pub registration: Registration,
    pub key: DeliveryKey,
    pub delivery_id: String,
}

/// Output of the pure [`plan`] step: reconciled records to persist prior to dispatch, and the
/// deliveries to attempt at `now`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Plan {
    pub records: BTreeMap<DeliveryKey, DeliveryRecord>,
    pub deliveries: Vec<PlannedDelivery>,
}

/// True for programs whose own channel delivers wakes and must never receive a second notice from
/// this watcher (`roomia mcp --claude-channel` owns Claude Code).
pub fn is_channel_owned(program: &str) -> bool {
    matches!(program, "claude" | "claude-code")
}

/// True for programs where every accepted notice starts a turn of its own, so a delivery that was
/// accepted, or may have been ([`Error::Ambiguous`]), is never sent again. Codex queues each notice durably and runs them all, one paid turn
/// each; OpenCode replays the same message id without a second turn, so it may be re-sent.
pub fn accepted_is_final(program: &str) -> bool {
    program == "codex"
}

fn backoff_for_attempts(attempts: u32) -> Option<TimeDelta> {
    let index = usize::try_from(attempts.checked_sub(1)?).ok()?;
    let secs = *BACKOFF_SECONDS.get(index)?;
    Some(TimeDelta::seconds(secs as i64))
}

fn elapsed_since(
    now: DateTime<Utc>,
    last_attempt_at: Option<DateTime<Utc>>,
    wait: TimeDelta,
) -> bool {
    match last_attempt_at {
        Some(at) => now.signed_duration_since(at) >= wait,
        None => true,
    }
}

/// Pure wake delivery planner.
///
/// Reconciles `records` against `watermark` and `registry` without I/O:
/// - drops `Consumed` and `Failed` records with watermark `<= watermark.acknowledged`: their mail is read, so they
///   cannot cause or hold back a notice, and [`Watcher::failure`] does not report them (one consumed by this call
///   drops next time);
/// - marks `Pending` and `Accepted` records with watermark `<= watermark.acknowledged` as
///   [`DeliveryState::Consumed`];
/// - considers only non-revoked [`WakeClass::Persistent`] registrations not owned by Claude's channel;
/// - coalesces unaccepted `Pending` records for a registration into one `Pending` at the highest unread watermark,
///   carrying retry state from transient failures so a failing endpoint cannot reset its retry bound on new mail;
/// - when newer mail arrives during an older delivery (`Accepted` or ambiguous), records the higher unread
///   watermark as `Pending` and holds it until the older delivery is consumed or fails;
/// - re-sends an `Accepted` watermark only when `watermark.acknowledged` has not moved and the backoff
///   (`5, 30, 120` seconds, max 3 retries) is due; marks it [`DeliveryState::Failed`] with a visible reason once
///   the last retry stays unacknowledged for [`ACCEPTED_ONCE_WAIT_SECONDS`];
/// - never re-sends an `Accepted` or ambiguous watermark for a program whose accepted notices each start a turn
///   ([`accepted_is_final`]); it marks `Failed` after [`ACCEPTED_ONCE_WAIT_SECONDS`] without acknowledgement, which
///   only lets newer mail send its own wake;
/// - starts a `Failed` watermark over with a full retry budget when the same session launched again since (a newer
///   generation) and no attempt could have reached the client ([`DeliveryRecord::maybe_sent`]).
pub fn plan(
    now: DateTime<Utc>,
    watermark: Watermark,
    registry: &Registry,
    records: &BTreeMap<DeliveryKey, DeliveryRecord>,
) -> Plan {
    let mut next_records = records.clone();
    let mut deliveries = Vec::new();

    // Drop finished records of mail already read, so `deliveries.json` does not grow for ever.
    next_records.retain(|key, record| {
        key.watermark > watermark.acknowledged
            || !matches!(
                record.state,
                DeliveryState::Consumed | DeliveryState::Failed
            )
    });

    // 1. Any non-terminal record covered by the acknowledged watermark becomes Consumed.
    for record in next_records.values_mut() {
        if record.key.watermark <= watermark.acknowledged
            && matches!(
                record.state,
                DeliveryState::Pending | DeliveryState::Accepted
            )
        {
            record.state = DeliveryState::Consumed;
            record.ambiguous = false;
        }
    }

    let unread = watermark.unread.filter(|&seq| seq > watermark.acknowledged);

    // 2. Plan per eligible registration.
    for entry in registry.entries() {
        if entry.revoked
            || entry.registration.class != WakeClass::Persistent
            || is_channel_owned(&entry.registration.program)
        {
            continue;
        }
        let registration = &entry.registration;
        let send_once = accepted_is_final(&registration.program);

        // Expire any Accepted record that will not be sent again (all 3 retries used, or a
        // program that takes each notice once) and still saw no movement in
        // `watermark.acknowledged` within the final wait window. An ambiguous record of a
        // program that takes each notice once expires the same way.
        let matching_keys: Vec<DeliveryKey> = next_records
            .keys()
            .filter(|key| key.matches_registration(registration))
            .cloned()
            .collect();

        for key in &matching_keys {
            if let Some(record) = next_records.get_mut(key) {
                match record.state {
                    DeliveryState::Accepted => {
                        let ack_moved = record
                            .accepted_acknowledged
                            .is_some_and(|base| watermark.acknowledged > base);
                        if ack_moved {
                            // Mailbox acknowledgement progressed since acceptance, so do not
                            // re-send immediately; reset the observation baseline so a later stall
                            // below this record's watermark still times out cleanly.
                            record.accepted_acknowledged = Some(watermark.acknowledged);
                            record.last_attempt_at = Some(now);
                        } else if send_once {
                            if elapsed_since(
                                now,
                                record.last_attempt_at,
                                TimeDelta::seconds(ACCEPTED_ONCE_WAIT_SECONDS as i64),
                            ) {
                                record.state = DeliveryState::Failed;
                                record.last_error = Some(format!(
                                    "wake was accepted but not acknowledged within \
                                     {ACCEPTED_ONCE_WAIT_SECONDS} s; it is not sent again"
                                ));
                            }
                        } else if record.attempts > MAX_RETRIES
                            && elapsed_since(
                                now,
                                record.last_attempt_at,
                                TimeDelta::seconds(ACCEPTED_ONCE_WAIT_SECONDS as i64),
                            )
                        {
                            record.state = DeliveryState::Failed;
                            record.last_error = Some(format!(
                                "wake was not acknowledged after {MAX_RETRIES} retries"
                            ));
                        }
                    }
                    DeliveryState::Pending if send_once && record.ambiguous => {
                        if elapsed_since(
                            now,
                            record.last_attempt_at,
                            TimeDelta::seconds(ACCEPTED_ONCE_WAIT_SECONDS as i64),
                        ) {
                            let reason = record.last_error.take().unwrap_or_default();
                            record.state = DeliveryState::Failed;
                            record.ambiguous = false;
                            record.last_error = Some(format!(
                                "wake may have been sent but was not acknowledged within \
                                 {ACCEPTED_ONCE_WAIT_SECONDS} s; it is not sent again: {reason}"
                            ));
                        }
                    }
                    DeliveryState::Pending if record.attempts > MAX_RETRIES => {
                        record.state = DeliveryState::Failed;
                        record.ambiguous = false;
                        if record.last_error.is_none() {
                            record.last_error =
                                Some(format!("delivery failed after {MAX_RETRIES} retries"));
                        }
                    }
                    DeliveryState::Failed
                        if key.watermark > watermark.acknowledged
                            && !record.maybe_sent
                            && record
                                .generation
                                .is_some_and(|tried| tried < registration.generation) =>
                    {
                        *record = DeliveryRecord::new_pending(key.clone());
                    }
                    _ => {}
                }
            }
        }

        // Coalesce unaccepted, non-ambiguous Pending records into the highest unread watermark.
        if let Some(highest_unread) = unread {
            let target_key = DeliveryKey::for_registration(registration, highest_unread);
            let stale_pending_keys: Vec<DeliveryKey> = next_records
                .iter()
                .filter(|(key, record)| {
                    key.matches_registration(registration)
                        && key.watermark < highest_unread
                        && record.state == DeliveryState::Pending
                        && !record.ambiguous
                })
                .map(|(key, _)| key.clone())
                .collect();

            let mut carried: Option<DeliveryRecord> = None;
            for old_key in stale_pending_keys {
                if let Some(removed) = next_records.remove(&old_key)
                    && carried
                        .as_ref()
                        .is_none_or(|kept| removed.attempts > kept.attempts)
                {
                    carried = Some(removed);
                }
            }

            next_records.entry(target_key).or_insert_with_key(|key| {
                let mut record = DeliveryRecord::new_pending(key.clone());
                if let Some(carried) = carried {
                    record.attempts = carried.attempts;
                    record.last_attempt_at = carried.last_attempt_at;
                    record.last_error = carried.last_error;
                    record.generation = carried.generation;
                    record.maybe_sent = carried.maybe_sent;
                }
                record
            });
        }

        // If no mail is currently unread, nothing should be dispatched.
        let Some(highest_unread) = unread else {
            continue;
        };

        // Check whether an older or current in-flight delivery (Accepted, or Pending after an
        // Ambiguous transport outcome) is still awaiting acknowledgement.
        let inflight_key = next_records
            .iter()
            .filter(|(key, record)| {
                key.matches_registration(registration)
                    && key.watermark > watermark.acknowledged
                    && (record.state == DeliveryState::Accepted
                        || (record.state == DeliveryState::Pending && record.ambiguous))
            })
            .map(|(key, _)| key.clone())
            .next();

        if let Some(key) = inflight_key {
            let record = &next_records[&key];
            match record.state {
                DeliveryState::Accepted => {
                    let ack_moved = record
                        .accepted_acknowledged
                        .is_some_and(|base| watermark.acknowledged > base);
                    if !send_once
                        && !ack_moved
                        && let Some(backoff) = backoff_for_attempts(record.attempts)
                        && elapsed_since(now, record.last_attempt_at, backoff)
                    {
                        deliveries.push(PlannedDelivery {
                            registration: registration.clone(),
                            key: key.clone(),
                            delivery_id: record.delivery_id.clone(),
                        });
                    }
                }
                DeliveryState::Pending => {
                    if !send_once
                        && let Some(backoff) = backoff_for_attempts(record.attempts)
                        && elapsed_since(now, record.last_attempt_at, backoff)
                    {
                        deliveries.push(PlannedDelivery {
                            registration: registration.clone(),
                            key: key.clone(),
                            delivery_id: record.delivery_id.clone(),
                        });
                    }
                }
                DeliveryState::Consumed | DeliveryState::Failed => {}
            }
            continue;
        }

        // No delivery is currently in flight: check the Pending record at `highest_unread`.
        let target_key = DeliveryKey::for_registration(registration, highest_unread);
        if let Some(record) = next_records.get(&target_key)
            && record.state == DeliveryState::Pending
        {
            let due = if record.attempts == 0 {
                true
            } else if let Some(backoff) = backoff_for_attempts(record.attempts) {
                elapsed_since(now, record.last_attempt_at, backoff)
            } else {
                false
            };
            if due {
                deliveries.push(PlannedDelivery {
                    registration: registration.clone(),
                    key: target_key,
                    delivery_id: record.delivery_id.clone(),
                });
            }
        }
    }

    Plan {
        records: next_records,
        deliveries,
    }
}

/// Token returned by [`Transport::deliver`] when the endpoint confirms receipt of the wake notice.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Accepted;

/// Error returned by [`Transport::deliver`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Error {
    /// Definite delivery failure prior to acceptance; retryable up to [`MAX_RETRIES`] with backoff.
    Transient(String),
    /// Delivery outcome is unknown (for example a timeout after sending); the notice may already
    /// be in flight, so retries wait for backoff and are skipped if the mailbox is acknowledged.
    /// Never retried for a program in [`accepted_is_final`].
    Ambiguous(String),
    /// Non-retryable failure; immediately marks the delivery [`DeliveryState::Failed`].
    Permanent(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Transient(reason) => write!(f, "transient delivery failure: {reason}"),
            Self::Ambiguous(reason) => write!(f, "ambiguous delivery failure: {reason}"),
            Self::Permanent(reason) => write!(f, "permanent delivery failure: {reason}"),
        }
    }
}

impl std::error::Error for Error {}

/// Client-adapter boundary that delivers one wake line to a registered session endpoint.
pub trait Transport {
    fn deliver(
        &self,
        registration: &Registration,
        delivery_id: &str,
        text: &str,
    ) -> std::result::Result<Accepted, Error>;
}

/// Resolves the [`Transport`] to use for a registration's `program`.
pub trait Transports {
    fn transport_for(&self, program: &str) -> Option<&dyn Transport>;
}

impl<T: Transport> Transports for T {
    fn transport_for(&self, _program: &str) -> Option<&dyn Transport> {
        Some(self)
    }
}

impl Transports for BTreeMap<String, Box<dyn Transport>> {
    fn transport_for(&self, program: &str) -> Option<&dyn Transport> {
        self.get(program).map(Box::as_ref)
    }
}

impl Transports for BTreeMap<&str, &dyn Transport> {
    fn transport_for(&self, program: &str) -> Option<&dyn Transport> {
        self.get(program).copied()
    }
}

impl Transports for [(&str, &dyn Transport)] {
    fn transport_for(&self, program: &str) -> Option<&dyn Transport> {
        self.iter()
            .find_map(|(name, transport)| (*name == program).then_some(*transport))
    }
}

/// How a [`run_bounded`] child ended.
pub(crate) enum ChildEnd {
    Exited(ExitStatus),
    /// Still running at the timeout; its process group was killed.
    TimedOut,
    /// Its state could not be read; its process group was killed.
    Lost(io::Error),
}

/// What a [`run_bounded`] child did: how it ended and what it wrote until then.
pub(crate) struct ChildOutput {
    pub end: ChildEnd,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Runs a client command for a [`Transport`] in its own process group, with `input` on its stdin.
/// Returns within `timeout` plus a short drain wait, even when a process the command started
/// keeps the output pipes open: at the timeout the whole group is killed, and the pipe readers are
/// only waited for that long. A command that exits by itself leaves its group running, since a
/// client may start its own background service. Fails only when the command cannot be started.
pub(crate) fn run_bounded(
    cmd: &mut Command,
    input: Option<&[u8]>,
    timeout: Duration,
) -> io::Result<ChildOutput> {
    let deadline = Instant::now() + timeout;
    cmd.stdin(input.map_or_else(Stdio::null, |_| Stdio::piped()));
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    let mut group = spawn_group(cmd)?;
    let stdout = group.child().stdout.take().map(PipeReader::start);
    let stderr = group.child().stderr.take().map(PipeReader::start);
    if let (Some(mut stdin), Some(input)) = (group.child().stdin.take(), input) {
        let _ = stdin.write_all(input);
    }

    let end = loop {
        let polled = group.child().try_wait();
        match polled {
            Ok(Some(status)) => break ChildEnd::Exited(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(CHILD_POLL),
            Ok(None) => {
                kill_group(&mut group);
                break ChildEnd::TimedOut;
            }
            Err(error) => {
                kill_group(&mut group);
                break ChildEnd::Lost(error);
            }
        }
    };

    let drained_by = Instant::now() + CHILD_DRAIN_WAIT;
    let finish = |reader: Option<PipeReader>| {
        reader
            .map(|reader| reader.finish(drained_by))
            .unwrap_or_default()
    };
    Ok(ChildOutput {
        end,
        stdout: finish(stdout),
        stderr: finish(stderr),
    })
}

/// Kills the child's whole group and reaps the child, waiting at most [`CHILD_DRAIN_WAIT`].
fn kill_group(group: &mut GroupChild) {
    let _ = group.stop(Stop::Kill);
    let _ = group.child().kill();
    let reaped_by = Instant::now() + CHILD_DRAIN_WAIT;
    while matches!(group.child().try_wait(), Ok(None)) && Instant::now() < reaped_by {
        thread::sleep(CHILD_POLL);
    }
}

/// How much of a child's output a [`PipeReader`] keeps.
pub(crate) const MAX_CHILD_OUTPUT: usize = 16 << 20;

/// Reads a child's pipe on a helper thread, so a chatty child cannot fill it, and keeps what was
/// read so far available when the pipe never reaches EOF.
struct PipeReader {
    data: Arc<Mutex<Vec<u8>>>,
    /// Never receives a value; disconnects when the reader thread is done.
    done: mpsc::Receiver<()>,
}

impl PipeReader {
    fn start(mut pipe: impl Read + Send + 'static) -> Self {
        let data = Arc::new(Mutex::new(Vec::new()));
        let shared = Arc::downgrade(&data);
        let (running, done) = mpsc::channel();
        thread::spawn(move || {
            let _running: mpsc::Sender<()> = running;
            let mut chunk = [0; 4096];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    // Once nobody waits for the output, or there is too much of it, keep emptying
                    // the pipe without storing it.
                    Ok(read) => {
                        if let Some(data) = shared.upgrade() {
                            let mut data = data.lock().unwrap_or_else(PoisonError::into_inner);
                            if data.len() < MAX_CHILD_OUTPUT {
                                data.extend_from_slice(&chunk[..read]);
                            }
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        Self { data, done }
    }

    /// What was read by EOF or by `deadline`, whichever comes first.
    fn finish(self, deadline: Instant) -> Vec<u8> {
        let left = deadline.saturating_duration_since(Instant::now());
        let _ = self.done.recv_timeout(left);
        let mut data = self.data.lock().unwrap_or_else(PoisonError::into_inner);
        std::mem::take(&mut *data)
    }
}

#[derive(Serialize, Deserialize)]
struct PersistedDeliveries {
    #[serde(default = "default_version")]
    version: u32,
    #[serde(default)]
    records: Vec<DeliveryRecord>,
}

/// Durable wake watcher coordinating a room's [`Registry`], [`DeliveryRecord`]s and [`plan`].
pub struct Watcher {
    room: PathBuf,
    persisted: bool,
    registry: Registry,
    records: BTreeMap<DeliveryKey, DeliveryRecord>,
    /// When the leader was last seen listening for mail; not persisted.
    listening_at: Option<DateTime<Utc>>,
}

impl Watcher {
    /// Creates an in-memory watcher for `room` that performs no filesystem writes.
    pub fn in_memory(room: impl Into<PathBuf>) -> Self {
        let room = room.into();
        Self {
            registry: Registry::in_memory(room.clone()),
            room,
            persisted: false,
            records: BTreeMap::new(),
            listening_at: None,
        }
    }

    /// Loads the persisted registry and delivery records for `room` from `<room>/wake/`.
    /// Leaves disk untouched when no wake files exist yet.
    pub fn load(room: impl AsRef<Path>) -> Result<Self> {
        let room = room.as_ref().to_path_buf();
        let registry = Registry::load(&room)?;
        let records = read_records(&room)?;
        Ok(Self {
            room,
            persisted: true,
            registry,
            records,
            listening_at: None,
        })
    }

    /// Reloads both `registry.json` and `deliveries.json` from disk.
    pub fn reload(&mut self) -> Result<()> {
        if self.persisted {
            self.registry.reload()?;
            self.records = read_records(&self.room)?;
        }
        Ok(())
    }

    /// Room state folder watched by this instance.
    pub fn room(&self) -> &Path {
        &self.room
    }

    /// Current registration registry.
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// All durable delivery records indexed by [`DeliveryKey`].
    pub fn records(&self) -> &BTreeMap<DeliveryKey, DeliveryRecord> {
        &self.records
    }

    /// Looks up a single delivery record by key.
    pub fn record(&self, key: &DeliveryKey) -> Option<&DeliveryRecord> {
        self.records.get(key)
    }

    /// The leader's newest wake when it was given up on ([`DeliveryState::Failed`], with the
    /// reason in `last_error`) and its mail is still unread at `watermark`. `None` while a wake
    /// is still being tried or waits for the leader to read.
    pub fn failure(&self, watermark: Watermark) -> Option<&DeliveryRecord> {
        let registration = self.registry.active(LEADER_RECIPIENT)?;
        self.records
            .values()
            .filter(|record| record.key.matches_registration(registration))
            .max_by_key(|record| record.key.watermark)
            .filter(|record| {
                record.state == DeliveryState::Failed
                    && record.key.watermark > watermark.acknowledged
            })
    }

    /// Registers a wake target in this watcher's [`Registry`].
    pub fn register(
        &mut self,
        registration: Registration,
    ) -> std::result::Result<(), RegistrationError> {
        self.registry.register(registration)
    }

    /// Revokes `generation` in this watcher's [`Registry`].
    pub fn revoke(&mut self, generation: u64) -> Result<bool> {
        self.registry.revoke(generation)
    }

    /// Whether wakes are held at `now` because the leader is listening for mail
    /// ([`leader_mail::listening`]) or was within [`LISTENING_GRACE_SECONDS`]: that wait already
    /// reports the mail. A host calls this on every poll, also without unread mail, so a listener
    /// that ends as the mail arrives has been seen.
    pub fn held_by_listener(&mut self, now: DateTime<Utc>) -> bool {
        if leader_mail::listening(&self.room) {
            self.listening_at = Some(now);
        }
        self.listening_at.is_some_and(|at| {
            now.signed_duration_since(at) < TimeDelta::seconds(LISTENING_GRACE_SECONDS as i64)
        })
    }

    /// Runs one wake cycle at `now`: reloads any external registry updates, runs [`plan`],
    /// persists updated/new [`DeliveryState::Pending`] records before dispatch, invokes the
    /// matching transport for each planned delivery with [`WAKE_TEXT`], and persists the resulting
    /// record states. Sends nothing while [`Self::held_by_listener`]. An attempt is timed when the
    /// transport returns (`now` plus the whole seconds spent delivering), so a slow delivery does
    /// not use up its own backoff. Returns the records attempted during this tick.
    pub fn tick<T: Transports + ?Sized>(
        &mut self,
        now: DateTime<Utc>,
        watermark: Watermark,
        transports: &T,
    ) -> Result<Vec<DeliveryRecord>> {
        if self.persisted {
            self.registry.reload()?;
        }

        let planned = plan(now, watermark, &self.registry, &self.records);
        if planned.records != self.records {
            self.records = planned.records;
            self.persist_records()?;
        }

        if planned.deliveries.is_empty() || self.held_by_listener(now) {
            return Ok(Vec::new());
        }

        let mut attempted = Vec::with_capacity(planned.deliveries.len());
        let mut delivering = Duration::ZERO;
        for delivery in planned.deliveries {
            let started = Instant::now();
            let outcome = match transports.transport_for(&delivery.registration.program) {
                Some(transport) => {
                    transport.deliver(&delivery.registration, &delivery.delivery_id, WAKE_TEXT)
                }
                None => Err(Error::Permanent(format!(
                    "no wake transport configured for program {}",
                    delivery.registration.program
                ))),
            };
            delivering += started.elapsed();
            let returned_at = now + TimeDelta::seconds(delivering.as_secs() as i64);

            if let Some(record) = self.records.get_mut(&delivery.key) {
                record.generation = Some(delivery.registration.generation);
                apply_delivery_outcome(record, returned_at, watermark.acknowledged, outcome);
                let snapshot = record.clone();
                self.persist_records()?;
                attempted.push(snapshot);
            }
        }

        Ok(attempted)
    }

    fn persist_records(&self) -> Result<()> {
        if !self.persisted {
            return Ok(());
        }
        let _lock = lock_wake_dir(&self.room)?;
        write_records(&self.room, &self.records)
    }
}

fn apply_delivery_outcome(
    record: &mut DeliveryRecord,
    now: DateTime<Utc>,
    acknowledged: u64,
    outcome: std::result::Result<Accepted, Error>,
) {
    record.attempts = record.attempts.saturating_add(1);
    record.last_attempt_at = Some(now);
    record.maybe_sent |= matches!(outcome, Ok(Accepted) | Err(Error::Ambiguous(_)));

    match outcome {
        Ok(Accepted) => {
            record.state = DeliveryState::Accepted;
            record.last_error = None;
            record.accepted_acknowledged = Some(acknowledged);
            record.ambiguous = false;
        }
        // A failed replay does not undo the acceptance: the client still holds the notice.
        Err(Error::Transient(reason) | Error::Ambiguous(reason))
            if record.state == DeliveryState::Accepted =>
        {
            record.last_error = Some(reason);
        }
        Err(Error::Transient(reason)) => {
            record.ambiguous = false;
            if record.attempts > MAX_RETRIES {
                record.state = DeliveryState::Failed;
                record.last_error = Some(format!(
                    "delivery failed after {MAX_RETRIES} retries: {reason}"
                ));
            } else {
                record.state = DeliveryState::Pending;
                record.last_error = Some(reason);
            }
        }
        Err(Error::Ambiguous(reason)) => {
            if record.attempts > MAX_RETRIES && !accepted_is_final(&record.key.program) {
                record.state = DeliveryState::Failed;
                record.ambiguous = false;
                record.last_error = Some(format!(
                    "ambiguous delivery failure after {MAX_RETRIES} retries: {reason}"
                ));
            } else {
                record.state = DeliveryState::Pending;
                record.ambiguous = true;
                record.last_error = Some(reason);
            }
        }
        Err(Error::Permanent(reason)) => {
            record.state = DeliveryState::Failed;
            record.ambiguous = false;
            record.last_error = Some(reason);
        }
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    a == b
        || matches!(
            (
                roomia_platform::fs::canonicalize(a),
                roomia_platform::fs::canonicalize(b),
            ),
            (Ok(ca), Ok(cb)) if ca == cb
        )
}

fn lock_wake_dir(room: &Path) -> Result<UnlockOnDrop> {
    let wake_dir = dir(room);
    roomia_platform::fs::create_private_dir(&wake_dir)
        .with_context(|| format!("creating {}", wake_dir.display()))?;
    let lock = roomia_platform::fs::open_dir_lock(&wake_dir)
        .with_context(|| format!("opening lock for {}", wake_dir.display()))?;
    lock.lock_file()
        .with_context(|| format!("locking {}", wake_dir.display()))?;
    Ok(UnlockOnDrop(lock))
}

fn read_registry_data(room: &Path) -> Result<RegistryData> {
    let path = registry_path(room);
    match fs::read(&path) {
        Ok(bytes) => {
            let mut data: RegistryData = serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing {}", path.display()))?;
            let max_entry = data
                .entries
                .values()
                .map(|entry| entry.registration.generation)
                .max();
            let max_revoked = data.revoked_generations.iter().copied().max();
            let floor = [data.highest_generation, max_entry, max_revoked]
                .into_iter()
                .flatten()
                .max();
            data.highest_generation = floor;
            Ok(data)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(RegistryData {
            version: SCHEMA_VERSION,
            ..RegistryData::default()
        }),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn write_registry_data(room: &Path, data: &RegistryData) -> Result<()> {
    let path = registry_path(room);
    let bytes = serde_json::to_vec_pretty(data)?;
    atomic_write_private(&path, &bytes).with_context(|| format!("writing {}", path.display()))
}

fn read_records(room: &Path) -> Result<BTreeMap<DeliveryKey, DeliveryRecord>> {
    let path = records_path(room);
    match fs::read(&path) {
        Ok(bytes) => {
            let persisted: PersistedDeliveries = serde_json::from_slice(&bytes)
                .with_context(|| format!("parsing {}", path.display()))?;
            let mut map = BTreeMap::new();
            for mut record in persisted.records {
                record.delivery_id = delivery_id(&record.key);
                map.insert(record.key.clone(), record);
            }
            Ok(map)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(error).with_context(|| format!("reading {}", path.display())),
    }
}

fn write_records(room: &Path, records: &BTreeMap<DeliveryKey, DeliveryRecord>) -> Result<()> {
    let path = records_path(room);
    let persisted = PersistedDeliveries {
        version: SCHEMA_VERSION,
        records: records.values().cloned().collect(),
    };
    let bytes = serde_json::to_vec_pretty(&persisted)?;
    atomic_write_private(&path, &bytes).with_context(|| format!("writing {}", path.display()))
}

/// The exact provider session id `record` is bound to: its recorded `session`, or for Codex —
/// whose record never learns the id of a new session — the thread id found in this launch's
/// rollout (`wake_codex::find_thread` under the leader's sessions folder, matched by the
/// leader's working directory and a start not before the launch, and not one of the room's jobs).
/// `None` for a session picked in Codex's own list: its rollout is older than this launch, so a
/// newer one is some other session.
pub fn bound_session_id(record: &crate::leaders::Record) -> Option<String> {
    if let Some(session) = record
        .session
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        return Some(session.to_owned());
    }
    if record.program != "codex" || record.picked {
        return None;
    }
    let home = crate::wake_codex::codex_home(record).ok()?;
    let sessions = crate::wake_codex::sessions_dir(home.as_deref())?;
    crate::wake_codex::find_thread(&sessions, &record.workspace, record.started, || {
        crate::jobs::session_ids(&record.room)
    })
}

/// Launch generations of active registrations in `registry` matching `record` (same program and
/// exact session id, resolved through [`bound_session_id`] for Codex).
pub fn matching_generations(registry: &Registry, record: &crate::leaders::Record) -> Vec<u64> {
    let Some(session_id) = bound_session_id(record) else {
        return Vec::new();
    };
    let mut matched = BTreeSet::new();
    for entry in registry.entries() {
        if !entry.revoked
            && entry.registration.program == record.program
            && entry.registration.session_id.as_deref() == Some(session_id.as_str())
        {
            matched.insert(entry.registration.generation);
        }
    }
    matched.into_iter().collect()
}

/// Revokes any persisted active registration in `room` matching `record`, after its leader was
/// ended. A failure is only reported: the leader is already gone.
pub fn revoke_record_on_disk(room: &Path, record: &crate::leaders::Record) {
    if !registry_path(room).is_file() {
        return;
    }
    let result = Registry::load(room).and_then(|mut registry| {
        for generation in matching_generations(&registry, record) {
            registry.revoke(generation)?;
        }
        Ok(())
    });
    if let Err(error) = result {
        eprintln!("wake revoke {}: {error:#}", room.display());
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::VecDeque};

    use chrono::TimeZone;

    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Call {
        recipient: String,
        program: String,
        session_id: Option<String>,
        generation: u64,
        endpoint: String,
        delivery_id: String,
        text: String,
    }

    type Hook = Box<dyn Fn(&Registration, &str, &str)>;

    struct FakeTransport {
        outcomes: RefCell<VecDeque<std::result::Result<Accepted, Error>>>,
        calls: RefCell<Vec<Call>>,
        on_deliver: Option<Hook>,
    }

    impl FakeTransport {
        fn accepting() -> Self {
            Self {
                outcomes: RefCell::new(VecDeque::new()),
                calls: RefCell::new(Vec::new()),
                on_deliver: None,
            }
        }

        fn with_outcomes(
            outcomes: impl IntoIterator<Item = std::result::Result<Accepted, Error>>,
        ) -> Self {
            Self {
                outcomes: RefCell::new(outcomes.into_iter().collect()),
                calls: RefCell::new(Vec::new()),
                on_deliver: None,
            }
        }

        fn with_hook(hook: impl Fn(&Registration, &str, &str) + 'static) -> Self {
            Self {
                outcomes: RefCell::new(VecDeque::new()),
                calls: RefCell::new(Vec::new()),
                on_deliver: Some(Box::new(hook)),
            }
        }

        fn calls(&self) -> Vec<Call> {
            self.calls.borrow().clone()
        }

        fn len(&self) -> usize {
            self.calls.borrow().len()
        }
    }

    impl Transport for FakeTransport {
        fn deliver(
            &self,
            registration: &Registration,
            delivery_id: &str,
            text: &str,
        ) -> std::result::Result<Accepted, Error> {
            if let Some(hook) = &self.on_deliver {
                hook(registration, delivery_id, text);
            }
            self.calls.borrow_mut().push(Call {
                recipient: registration.recipient.clone(),
                program: registration.program.clone(),
                session_id: registration.session_id.clone(),
                generation: registration.generation,
                endpoint: registration.endpoint.clone(),
                delivery_id: delivery_id.to_owned(),
                text: text.to_owned(),
            });
            self.outcomes
                .borrow_mut()
                .pop_front()
                .unwrap_or(Ok(Accepted))
        }
    }

    fn base_time() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 21, 12, 0, 0)
            .single()
            .expect("valid timestamp")
    }

    fn reg(room: &Path, program: &str, session: Option<&str>, generation: u64) -> Registration {
        Registration::new(
            room,
            LEADER_RECIPIENT,
            program,
            session.map(str::to_owned),
            generation,
            format!("endpoint://{program}/{generation}"),
        )
    }

    #[cfg(unix)]
    #[test]
    fn a_child_cannot_fill_the_memory() -> Result<()> {
        let mut cmd = Command::new("head");
        cmd.args(["-c", "20000000", "/dev/zero"]);
        let output = run_bounded(&mut cmd, None, Duration::from_secs(30))?;
        assert!(matches!(output.end, ChildEnd::Exited(status) if status.success()));
        assert!(output.stdout.len() < MAX_CHILD_OUTPUT + 4096);
        Ok(())
    }

    #[test]
    fn wake_text_is_one_short_fixed_line_without_mail_content() {
        assert!(!WAKE_TEXT.contains('\n'));
        assert!(WAKE_TEXT.len() <= 80);
        assert!(WAKE_TEXT.to_ascii_lowercase().contains("mail"));
        assert!(WAKE_TEXT.contains("readmail"));
    }

    #[test]
    fn delivery_id_is_deterministic_and_separates_fields() {
        let room = Path::new("/rooms/alpha");
        let a = DeliveryKey {
            room: room.to_path_buf(),
            recipient: "ab".into(),
            program: "c".into(),
            session_id: None,
            watermark: 7,
        };
        let b = DeliveryKey {
            room: room.to_path_buf(),
            recipient: "a".into(),
            program: "bc".into(),
            session_id: None,
            watermark: 7,
        };
        let empty_session = DeliveryKey {
            session_id: Some(String::new()),
            ..a.clone()
        };
        let next_watermark = DeliveryKey {
            watermark: 8,
            ..a.clone()
        };
        assert_eq!(a.delivery_id(), delivery_id(&a));
        assert_eq!(a.delivery_id().len(), 64);
        assert_ne!(a.delivery_id(), b.delivery_id());
        assert_ne!(a.delivery_id(), empty_session.delivery_id());
        assert_ne!(a.delivery_id(), next_watermark.delivery_id());
    }

    #[test]
    fn coalesces_unread_watermarks_and_keeps_newer_mail_pending_until_older_is_consumed()
    -> Result<()> {
        let room = tempfile::tempdir()?;
        let t0 = base_time();
        let transport = FakeTransport::accepting();
        let mut watcher = Watcher::load(room.path())?;
        let registration = reg(room.path(), "codex", Some("sess-1"), 1);
        watcher.register(registration.clone())?;

        // Three messages arrive before the first tick: coalesce to one delivery at watermark 3.
        let attempted = watcher.tick(
            t0,
            Watermark {
                unread: Some(3),
                acknowledged: 0,
            },
            &transport,
        )?;
        assert_eq!(attempted.len(), 1);
        assert_eq!(attempted[0].key.watermark, 3);
        assert_eq!(attempted[0].state, DeliveryState::Accepted);
        assert_eq!(transport.len(), 1);
        assert_eq!(transport.calls()[0].text, WAKE_TEXT);
        assert_eq!(watcher.records().len(), 1);

        // Newer mails 4 and 5 arrive while watermark 3 is still in delivery (unacknowledged).
        // They coalesce to one Pending record at watermark 5 without spamming a second wake yet.
        assert!(
            watcher
                .tick(
                    t0 + TimeDelta::seconds(1),
                    Watermark {
                        unread: Some(4),
                        acknowledged: 0,
                    },
                    &transport,
                )?
                .is_empty()
        );
        assert!(
            watcher
                .tick(
                    t0 + TimeDelta::seconds(2),
                    Watermark {
                        unread: Some(5),
                        acknowledged: 0,
                    },
                    &transport,
                )?
                .is_empty()
        );
        assert_eq!(transport.len(), 1);
        let key3 = DeliveryKey::for_registration(&registration, 3);
        let key4 = DeliveryKey::for_registration(&registration, 4);
        let key5 = DeliveryKey::for_registration(&registration, 5);
        assert_eq!(
            watcher.record(&key3).unwrap().state,
            DeliveryState::Accepted
        );
        assert!(
            watcher.record(&key4).is_none(),
            "pending 4 coalesced into 5"
        );
        assert_eq!(watcher.record(&key5).unwrap().state, DeliveryState::Pending);

        // When the leader acknowledges up to 3 while 5 remains unread, the pure planner marks 3
        // Consumed, keeps 5 Pending, and schedules 5 for immediate delivery.
        let planned = plan(
            t0 + TimeDelta::seconds(3),
            Watermark {
                unread: Some(5),
                acknowledged: 3,
            },
            watcher.registry(),
            watcher.records(),
        );
        assert_eq!(planned.records[&key3].state, DeliveryState::Consumed);
        assert_eq!(planned.records[&key5].state, DeliveryState::Pending);
        assert_eq!(planned.deliveries.len(), 1);
        assert_eq!(planned.deliveries[0].key, key5);

        let attempted = watcher.tick(
            t0 + TimeDelta::seconds(3),
            Watermark {
                unread: Some(5),
                acknowledged: 3,
            },
            &transport,
        )?;
        assert_eq!(attempted.len(), 1);
        assert_eq!(attempted[0].key, key5);
        assert_eq!(attempted[0].state, DeliveryState::Accepted);
        assert_eq!(
            watcher.record(&key3).unwrap().state,
            DeliveryState::Consumed
        );
        assert_eq!(
            watcher.record(&key5).unwrap().state,
            DeliveryState::Accepted
        );
        assert_eq!(transport.len(), 2);
        Ok(())
    }

    #[test]
    fn retries_with_backoff_and_gives_up_with_visible_reason() -> Result<()> {
        let room = tempfile::tempdir()?;
        let t0 = base_time();
        let transport = FakeTransport::with_outcomes([
            Err(Error::Transient("socket refused".into())),
            Err(Error::Transient("socket refused".into())),
            Err(Error::Transient("socket refused".into())),
            Err(Error::Transient("socket refused".into())),
        ]);
        let mut watcher = Watcher::load(room.path())?;
        let registration = reg(room.path(), "codex", Some("sess-retry"), 1);
        watcher.register(registration.clone())?;
        let wm = Watermark {
            unread: Some(1),
            acknowledged: 0,
        };
        let key = DeliveryKey::for_registration(&registration, 1);

        // Initial attempt at t = 0 fails transiently -> Pending with 1 attempt.
        watcher.tick(t0, wm, &transport)?;
        assert_eq!(transport.len(), 1);
        assert_eq!(watcher.record(&key).unwrap().state, DeliveryState::Pending);
        assert_eq!(watcher.record(&key).unwrap().attempts, 1);
        assert_eq!(
            watcher.record(&key).unwrap().last_error.as_deref(),
            Some("socket refused")
        );

        // Retry 1 backoff is 5 s (due at t + 5).
        watcher.tick(t0 + TimeDelta::seconds(4), wm, &transport)?;
        assert_eq!(transport.len(), 1);
        watcher.tick(t0 + TimeDelta::seconds(5), wm, &transport)?;
        assert_eq!(transport.len(), 2);
        assert_eq!(watcher.record(&key).unwrap().state, DeliveryState::Pending);
        assert_eq!(watcher.record(&key).unwrap().attempts, 2);

        // Retry 2 backoff is 30 s (due at t + 35).
        watcher.tick(t0 + TimeDelta::seconds(34), wm, &transport)?;
        assert_eq!(transport.len(), 2);
        watcher.tick(t0 + TimeDelta::seconds(35), wm, &transport)?;
        assert_eq!(transport.len(), 3);
        assert_eq!(watcher.record(&key).unwrap().state, DeliveryState::Pending);
        assert_eq!(watcher.record(&key).unwrap().attempts, 3);

        // Retry 3 backoff is 120 s (due at t + 155). Failing the 3rd retry marks Failed.
        watcher.tick(t0 + TimeDelta::seconds(154), wm, &transport)?;
        assert_eq!(transport.len(), 3);
        watcher.tick(t0 + TimeDelta::seconds(155), wm, &transport)?;
        assert_eq!(transport.len(), 4);
        let failed = watcher.record(&key).unwrap();
        assert_eq!(failed.state, DeliveryState::Failed);
        assert_eq!(failed.attempts, 4);
        let reason = failed
            .last_error
            .as_deref()
            .expect("visible failure reason");
        assert!(
            reason.contains("3 retries") && reason.contains("socket refused"),
            "unexpected failure reason: {reason}"
        );

        // Once Failed, later ticks do not retry again.
        watcher.tick(t0 + TimeDelta::seconds(400), wm, &transport)?;
        assert_eq!(transport.len(), 4);
        Ok(())
    }

    #[test]
    fn accepted_and_ambiguous_deliveries_retry_only_when_unacknowledged_and_eventually_fail()
    -> Result<()> {
        let room = tempfile::tempdir()?;
        let t0 = base_time();
        let transport = FakeTransport::with_outcomes([
            Err(Error::Ambiguous("timed out reading reply".into())),
            Ok(Accepted),
            Ok(Accepted),
            Ok(Accepted),
        ]);
        let mut watcher = Watcher::load(room.path())?;
        let registration = reg(room.path(), "opencode", Some("sess-ack"), 1);
        watcher.register(registration.clone())?;
        let wm = Watermark {
            unread: Some(2),
            acknowledged: 0,
        };
        let key = DeliveryKey::for_registration(&registration, 2);

        // Attempt 1 is ambiguous: suppressed until the 5 s backoff elapses.
        watcher.tick(t0, wm, &transport)?;
        assert_eq!(transport.len(), 1);
        assert_eq!(watcher.record(&key).unwrap().state, DeliveryState::Pending);
        assert!(watcher.record(&key).unwrap().ambiguous);
        watcher.tick(t0 + TimeDelta::seconds(2), wm, &transport)?;
        assert_eq!(transport.len(), 1);

        // Retry 1 at +5 s succeeds -> Accepted (attempts = 2).
        watcher.tick(t0 + TimeDelta::seconds(5), wm, &transport)?;
        assert_eq!(transport.len(), 2);
        assert_eq!(watcher.record(&key).unwrap().state, DeliveryState::Accepted);
        assert!(!watcher.record(&key).unwrap().ambiguous);

        // If the acknowledged mark moved (0 -> 1, still < 2), Accepted is not re-sent at +35 s.
        let moved_wm = Watermark {
            unread: Some(2),
            acknowledged: 1,
        };
        watcher.tick(t0 + TimeDelta::seconds(35), moved_wm, &transport)?;
        assert_eq!(transport.len(), 2);

        // Once acknowledged stalls at 1, retries 2 (+30 s from +35 s -> +65 s) and 3 (+120 s ->
        // +185 s) fire, and after `ACCEPTED_ONCE_WAIT_SECONDS` more the record expires to Failed.
        watcher.tick(t0 + TimeDelta::seconds(64), moved_wm, &transport)?;
        assert_eq!(transport.len(), 2);
        watcher.tick(t0 + TimeDelta::seconds(65), moved_wm, &transport)?;
        assert_eq!(transport.len(), 3);
        watcher.tick(t0 + TimeDelta::seconds(185), moved_wm, &transport)?;
        assert_eq!(transport.len(), 4);
        assert_eq!(watcher.record(&key).unwrap().state, DeliveryState::Accepted);
        assert_eq!(watcher.record(&key).unwrap().attempts, 4);

        // Before the final acknowledgement wait elapses, stays Accepted with no new send.
        let expired = 185 + ACCEPTED_ONCE_WAIT_SECONDS as i64;
        watcher.tick(t0 + TimeDelta::seconds(expired - 1), moved_wm, &transport)?;
        assert_eq!(watcher.record(&key).unwrap().state, DeliveryState::Accepted);
        assert_eq!(transport.len(), 4);

        // Without acknowledgement in that wait after retry 3, marked Failed with a reason.
        watcher.tick(t0 + TimeDelta::seconds(expired), moved_wm, &transport)?;
        assert_eq!(transport.len(), 4);
        let failed = watcher.record(&key).unwrap();
        assert_eq!(failed.state, DeliveryState::Failed);
        assert!(
            failed
                .last_error
                .as_deref()
                .is_some_and(|msg| msg.contains("not acknowledged after 3 retries")),
            "{failed:?}"
        );
        Ok(())
    }

    #[test]
    fn accepted_codex_wake_is_sent_once_and_only_newer_mail_wakes_again() -> Result<()> {
        let room = tempfile::tempdir()?;
        let t0 = base_time();
        let transport = FakeTransport::accepting();
        let mut watcher = Watcher::load(room.path())?;
        let registration = reg(room.path(), "codex", Some("sess-once"), 1);
        watcher.register(registration.clone())?;
        let wm = |unread| Watermark {
            unread: Some(unread),
            acknowledged: 0,
        };
        let key1 = DeliveryKey::for_registration(&registration, 1);
        let key2 = DeliveryKey::for_registration(&registration, 2);

        // The leader is mid-turn and reads nothing: none of the 5, 30 and 120 s retries fire.
        watcher.tick(t0, wm(1), &transport)?;
        for offset in [5, 35, 155, 275, 1000] {
            watcher.tick(t0 + TimeDelta::seconds(offset), wm(1), &transport)?;
        }
        assert_eq!(transport.len(), 1);
        assert_eq!(
            watcher.record(&key1).unwrap().state,
            DeliveryState::Accepted
        );

        // Newer mail waits for the accepted notice, which will read it too.
        let wait = ACCEPTED_ONCE_WAIT_SECONDS as i64;
        watcher.tick(t0 + TimeDelta::seconds(wait - 1), wm(2), &transport)?;
        assert_eq!(transport.len(), 1);
        assert_eq!(watcher.record(&key2).unwrap().state, DeliveryState::Pending);

        // An accepted notice that was never acted on does not block newer mail for ever.
        watcher.tick(t0 + TimeDelta::seconds(wait), wm(2), &transport)?;
        assert_eq!(transport.len(), 2);
        let expired = watcher.record(&key1).unwrap();
        assert_eq!(expired.state, DeliveryState::Failed);
        assert!(
            expired
                .last_error
                .as_deref()
                .is_some_and(|reason| reason.contains("not sent again")),
            "{expired:?}"
        );

        // Without newer mail, expiry sends nothing.
        watcher.tick(t0 + TimeDelta::seconds(3 * wait), wm(2), &transport)?;
        assert_eq!(watcher.record(&key2).unwrap().state, DeliveryState::Failed);
        assert_eq!(transport.len(), 2);
        Ok(())
    }

    #[test]
    fn ambiguous_codex_wake_is_never_sent_again() -> Result<()> {
        let t0 = base_time();
        let wait = ACCEPTED_ONCE_WAIT_SECONDS as i64;
        let wm = |unread| Watermark {
            unread: Some(unread),
            acknowledged: 0,
        };
        // The ambiguous attempt is the first one, or the last one the retry budget allows.
        for (refused, ambiguous_at) in [(0, 0), (3, 155)] {
            let room = tempfile::tempdir()?;
            let mut outcomes = vec![Err(Error::Transient("refused".into())); refused];
            outcomes.push(Err(Error::Ambiguous("timed out".into())));
            let transport = FakeTransport::with_outcomes(outcomes);
            let mut watcher = Watcher::load(room.path())?;
            let registration = reg(room.path(), "codex", Some("sess-ambiguous"), 1);
            watcher.register(registration.clone())?;
            let key1 = DeliveryKey::for_registration(&registration, 1);
            let key2 = DeliveryKey::for_registration(&registration, 2);

            for offset in [0, 5, 35, 155, 1000] {
                watcher.tick(t0 + TimeDelta::seconds(offset), wm(1), &transport)?;
            }
            assert_eq!(transport.len(), refused + 1);

            // Newer mail waits for the notice that may be queued.
            let expired = t0 + TimeDelta::seconds(ambiguous_at + wait);
            watcher.tick(expired - TimeDelta::seconds(1), wm(2), &transport)?;
            assert_eq!(transport.len(), refused + 1);
            assert!(watcher.record(&key1).unwrap().ambiguous);
            assert_eq!(watcher.record(&key2).unwrap().state, DeliveryState::Pending);

            watcher.tick(expired, wm(2), &transport)?;
            assert_eq!(transport.len(), refused + 2);
            let failed = watcher.record(&key1).unwrap();
            assert_eq!(failed.state, DeliveryState::Failed);
            let reason = failed.last_error.as_deref().unwrap();
            assert!(reason.contains("not sent again"), "{reason}");
            assert!(reason.contains("timed out"), "{reason}");
        }
        Ok(())
    }

    #[test]
    fn accepted_opencode_wake_holds_newer_mail_long_after_its_last_retry() -> Result<()> {
        let t0 = base_time();
        let wm = |unread| Watermark {
            unread: Some(unread),
            acknowledged: 0,
        };
        // A replay that fails leaves the first acceptance standing.
        for replay in [
            Ok(Accepted),
            Err(Error::Transient("status 503".into())),
            Err(Error::Ambiguous("timed out".into())),
        ] {
            let room = tempfile::tempdir()?;
            let mut outcomes = vec![Ok(Accepted)];
            outcomes.extend(vec![replay.clone(); 3]);
            let transport = FakeTransport::with_outcomes(outcomes);
            let mut watcher = Watcher::load(room.path())?;
            let registration = reg(room.path(), "opencode", Some("sess-turn"), 1);
            watcher.register(registration.clone())?;
            let key1 = DeliveryKey::for_registration(&registration, 1);
            let key2 = DeliveryKey::for_registration(&registration, 2);

            for offset in [0, 5, 35, 155] {
                watcher.tick(t0 + TimeDelta::seconds(offset), wm(1), &transport)?;
            }
            assert_eq!(transport.len(), 4, "{replay:?}");

            // The leader is still in its turn: newer mail queues no second one.
            let expired = 155 + ACCEPTED_ONCE_WAIT_SECONDS as i64;
            for offset in [275, 1000, expired - 1] {
                watcher.tick(t0 + TimeDelta::seconds(offset), wm(2), &transport)?;
            }
            assert_eq!(transport.len(), 4, "{replay:?}");
            assert_eq!(
                watcher.record(&key1).unwrap().state,
                DeliveryState::Accepted
            );
            assert_eq!(watcher.record(&key2).unwrap().state, DeliveryState::Pending);

            // A notice that was never acted on does not block newer mail for ever.
            watcher.tick(t0 + TimeDelta::seconds(expired), wm(2), &transport)?;
            assert_eq!(transport.len(), 5, "{replay:?}");
            assert_eq!(watcher.record(&key1).unwrap().state, DeliveryState::Failed);
        }
        Ok(())
    }

    #[test]
    fn a_new_launch_retries_only_a_failed_wake_that_cannot_have_been_sent() -> Result<()> {
        let t0 = base_time();
        let mail = Watermark {
            unread: Some(1),
            acknowledged: 0,
        };
        for (outcome, sent_again) in [
            (Err(Error::Permanent("refused".into())), true),
            (Err(Error::Ambiguous("timed out".into())), false),
            (Ok(Accepted), false),
        ] {
            let room = tempfile::tempdir()?;
            let transport = FakeTransport::with_outcomes(vec![outcome.clone(); 4]);
            let mut watcher = Watcher::load(room.path())?;
            watcher.register(reg(room.path(), "codex", Some("sess-again"), 1))?;
            assert!(watcher.failure(mail).is_none());
            for offset in [0, 5, 35, 155, ACCEPTED_ONCE_WAIT_SECONDS as i64] {
                watcher.tick(t0 + TimeDelta::seconds(offset), mail, &transport)?;
            }
            let failed = watcher.failure(mail).expect("the failure is reported");
            assert!(failed.last_error.is_some(), "{failed:?}");
            // Read mail needs no wake, so there is nothing left to report.
            let read = Watermark {
                unread: None,
                acknowledged: 1,
            };
            assert!(watcher.failure(read).is_none());

            // The same session launched again, after an app restart.
            let mut watcher = Watcher::load(room.path())?;
            watcher.register(reg(room.path(), "codex", Some("sess-again"), 2))?;
            let retry = FakeTransport::accepting();
            for offset in [3600, 3700] {
                watcher.tick(t0 + TimeDelta::seconds(offset), mail, &retry)?;
            }
            assert_eq!(retry.len(), usize::from(sent_again), "{outcome:?}");
            assert_eq!(watcher.failure(mail).is_none(), sent_again, "{outcome:?}");
        }
        Ok(())
    }

    #[test]
    fn attempt_time_is_taken_after_the_delivery_returns() -> Result<()> {
        let room = tempfile::tempdir()?;
        let t0 = base_time();
        let transport =
            FakeTransport::with_hook(|_, _, _| thread::sleep(Duration::from_millis(1100)));
        let mut watcher = Watcher::load(room.path())?;
        watcher.register(reg(room.path(), "codex", Some("sess-slow"), 1))?;
        let attempted = watcher.tick(
            t0,
            Watermark {
                unread: Some(1),
                acknowledged: 0,
            },
            &transport,
        )?;
        assert!(attempted[0].last_attempt_at.unwrap() >= t0 + TimeDelta::seconds(1));
        Ok(())
    }

    #[test]
    fn wake_is_held_while_the_leader_listens_and_shortly_after() -> Result<()> {
        let room = tempfile::tempdir()?;
        let t0 = base_time();
        let transport = FakeTransport::accepting();
        let mut watcher = Watcher::load(room.path())?;
        watcher.register(reg(room.path(), "codex", Some("sess-listen"), 1))?;
        let wm = Watermark {
            unread: Some(1),
            acknowledged: 0,
        };

        // Hold the listener's lock, as `leader_mail::listen` does while it waits.
        fs::create_dir_all(leader_mail::dir(room.path()))?;
        let lock = fs::File::create(leader_mail::dir(room.path()).join("listening.lock"))?;
        lock.lock_file()?;
        assert!(leader_mail::listening(room.path()));
        assert!(watcher.held_by_listener(t0));
        lock.unlock_file()?;

        // The listener ended with the mail; the leader gets time to read it.
        let grace = LISTENING_GRACE_SECONDS as i64;
        watcher.tick(t0 + TimeDelta::seconds(grace - 1), wm, &transport)?;
        assert_eq!(transport.len(), 0);
        assert_eq!(watcher.records().len(), 1, "the delivery stays recorded");

        // Still unread after that: the wake goes out.
        watcher.tick(t0 + TimeDelta::seconds(grace), wm, &transport)?;
        assert_eq!(transport.len(), 1);
        Ok(())
    }

    #[test]
    fn registry_files_without_a_codex_home_still_load() -> Result<()> {
        let room = tempfile::tempdir()?;
        let mut registration = reg(room.path(), "codex", Some("sess-home"), 1);
        Registry::load(room.path())?.register(registration.clone())?;
        // Without a home the file has the shape older versions wrote.
        assert!(!fs::read_to_string(registry_path(room.path()))?.contains("codex_home"));
        let mut registry = Registry::load(room.path())?;
        assert_eq!(registry.active(LEADER_RECIPIENT), Some(&registration));

        registration.codex_home = Some(PathBuf::from("/homes/codex2"));
        registry.register(registration.clone())?;
        assert_eq!(
            Registry::load(room.path())?.active(LEADER_RECIPIENT),
            Some(&registration)
        );
        Ok(())
    }

    #[test]
    fn coalescing_during_transient_backoff_preserves_retry_budget_and_integrates_with_leader_mail()
    -> Result<()> {
        use crate::{
            events::{self, Event, Kind},
            leader_mail,
        };

        let room = tempfile::tempdir()?;
        let t0 = base_time();
        let make_event = |key: &str, line: &str| Event {
            seq: 0,
            at: t0,
            kind: Kind::Finished,
            key: key.into(),
            job: Some(key.into()),
            finished: None,
            agent: None,
            chair: None,
            status: None,
            line: line.into(),
            text: None,
        };

        let codex_transport = FakeTransport::with_outcomes([
            Err(Error::Transient("pipe not ready".into())),
            Ok(Accepted),
        ]);
        let opencode_transport =
            FakeTransport::with_outcomes([Err(Error::Permanent("endpoint closed".into()))]);
        let mut transports: BTreeMap<&str, &dyn Transport> = BTreeMap::new();
        transports.insert("codex", &codex_transport);
        transports.insert("opencode", &opencode_transport);

        let mut watcher = Watcher::load(room.path())?;
        watcher.register(reg(room.path(), "codex", Some("cx-1"), 1))?;

        events::append(room.path(), [make_event("j1", "secret mail body one")])?;
        watcher.tick(t0, leader_mail::watermark(room.path())?, &transports)?;
        assert_eq!(codex_transport.len(), 1);
        assert!(!codex_transport.calls()[0].text.contains("secret mail body"));

        // Second event arrives 2 s later during the 5 s backoff: coalesces to watermark 2 without
        // bypassing the 5 s backoff or resetting the attempt counter.
        events::append(room.path(), [make_event("j2", "secret mail body two")])?;
        assert!(
            watcher
                .tick(
                    t0 + TimeDelta::seconds(2),
                    leader_mail::watermark(room.path())?,
                    &transports,
                )?
                .is_empty()
        );
        assert_eq!(codex_transport.len(), 1);
        assert_eq!(watcher.records().len(), 1);
        let key2 =
            DeliveryKey::for_registration(watcher.registry().active(LEADER_RECIPIENT).unwrap(), 2);
        assert_eq!(watcher.record(&key2).unwrap().attempts, 1);

        // At +5 s retry 1 fires at coalesced watermark 2 and succeeds.
        watcher.tick(
            t0 + TimeDelta::seconds(5),
            leader_mail::watermark(room.path())?,
            &transports,
        )?;
        assert_eq!(codex_transport.len(), 2);
        assert_eq!(
            watcher.record(&key2).unwrap().state,
            DeliveryState::Accepted
        );
        assert_eq!(watcher.record(&key2).unwrap().attempts, 2);

        // Reading leader mail advances the acknowledged watermark and marks record 2 Consumed.
        let mail_text = leader_mail::read_text(room.path())?;
        assert!(mail_text.contains("secret mail body one"));
        assert!(mail_text.contains("secret mail body two"));
        watcher.tick(
            t0 + TimeDelta::seconds(6),
            leader_mail::watermark(room.path())?,
            &transports,
        )?;
        assert_eq!(
            watcher.record(&key2).unwrap().state,
            DeliveryState::Consumed
        );

        // Permanent transport failure marks Failed on the first attempt without retrying.
        let oc_reg = reg(room.path(), "opencode", Some("oc-1"), 2);
        watcher.register(oc_reg.clone())?;
        events::append(room.path(), [make_event("j3", "third event")])?;
        watcher.tick(
            t0 + TimeDelta::seconds(7),
            leader_mail::watermark(room.path())?,
            &transports,
        )?;
        let key3 = DeliveryKey::for_registration(&oc_reg, 3);
        assert_eq!(opencode_transport.len(), 1);
        assert_eq!(watcher.record(&key3).unwrap().state, DeliveryState::Failed);
        assert_eq!(
            watcher.record(&key3).unwrap().last_error.as_deref(),
            Some("endpoint closed")
        );
        watcher.tick(
            t0 + TimeDelta::seconds(20),
            leader_mail::watermark(room.path())?,
            &transports,
        )?;
        assert_eq!(opencode_transport.len(), 1);
        Ok(())
    }

    #[test]
    fn consumes_record_on_acknowledge_including_after_ambiguous_attempt() -> Result<()> {
        let room = tempfile::tempdir()?;
        let t0 = base_time();
        let transport = FakeTransport::with_outcomes([
            Ok(Accepted),
            Err(Error::Ambiguous("eof after write".into())),
        ]);
        let mut watcher = Watcher::load(room.path())?;
        let registration = reg(room.path(), "codex", Some("sess-consume"), 1);
        watcher.register(registration.clone())?;

        // Accepted record becomes Consumed once `acknowledged` reaches its watermark.
        watcher.tick(
            t0,
            Watermark {
                unread: Some(2),
                acknowledged: 0,
            },
            &transport,
        )?;
        let key2 = DeliveryKey::for_registration(&registration, 2);
        assert_eq!(
            watcher.record(&key2).unwrap().state,
            DeliveryState::Accepted
        );

        watcher.tick(
            t0 + TimeDelta::seconds(1),
            Watermark {
                unread: None,
                acknowledged: 2,
            },
            &transport,
        )?;
        assert_eq!(
            watcher.record(&key2).unwrap().state,
            DeliveryState::Consumed
        );
        assert_eq!(transport.len(), 1);

        // Ambiguous record also becomes Consumed without retrying if acknowledged before backoff.
        watcher.tick(
            t0 + TimeDelta::seconds(2),
            Watermark {
                unread: Some(3),
                acknowledged: 2,
            },
            &transport,
        )?;
        let key3 = DeliveryKey::for_registration(&registration, 3);
        assert_eq!(watcher.record(&key3).unwrap().state, DeliveryState::Pending);
        assert!(watcher.record(&key3).unwrap().ambiguous);

        watcher.tick(
            t0 + TimeDelta::seconds(3),
            Watermark {
                unread: None,
                acknowledged: 3,
            },
            &transport,
        )?;
        assert_eq!(
            watcher.record(&key3).unwrap().state,
            DeliveryState::Consumed
        );
        assert!(!watcher.record(&key3).unwrap().ambiguous);
        assert_eq!(transport.len(), 2);
        Ok(())
    }

    #[test]
    fn prunes_finished_records_of_read_mail_and_keeps_an_unread_failure() -> Result<()> {
        let room = tempfile::tempdir()?;
        let t0 = base_time();
        let transport =
            FakeTransport::with_outcomes([Ok(Accepted), Err(Error::Permanent("refused".into()))]);
        let mut watcher = Watcher::load(room.path())?;
        let registration = reg(room.path(), "codex", Some("sess-prune"), 1);
        watcher.register(registration.clone())?;
        let key = |watermark| DeliveryKey::for_registration(&registration, watermark);
        let mail = |unread, acknowledged| Watermark {
            unread,
            acknowledged,
        };

        watcher.tick(t0, mail(Some(1), 0), &transport)?;
        watcher.tick(t0 + TimeDelta::seconds(1), mail(None, 1), &transport)?;
        watcher.tick(t0 + TimeDelta::seconds(2), mail(Some(2), 1), &transport)?;
        let on_disk = read_records(room.path())?;
        assert!(!on_disk.contains_key(&key(1)), "read mail is pruned");
        assert_eq!(on_disk[&key(2)].state, DeliveryState::Failed);
        assert!(watcher.failure(mail(Some(2), 1)).is_some());

        // A failure whose mail is still unread stays when newer mail is tried.
        watcher.tick(t0 + TimeDelta::seconds(3), mail(Some(3), 1), &transport)?;
        assert!(watcher.record(&key(2)).is_some());
        assert_eq!(transport.len(), 3);

        // Once read, the next tick consumes the open record and drops the failed one.
        watcher.tick(t0 + TimeDelta::seconds(4), mail(None, 3), &transport)?;
        let on_disk = read_records(room.path())?;
        assert_eq!(on_disk.len(), 1);
        assert_eq!(on_disk[&key(3)].state, DeliveryState::Consumed);
        assert_eq!(transport.len(), 3);
        Ok(())
    }

    #[test]
    fn rejects_stale_and_revoked_generations_and_persists_atomically() -> Result<()> {
        let room = tempfile::tempdir()?;
        let mut registry = Registry::load(room.path())?;
        assert!(
            !dir(room.path()).exists(),
            "load leaves empty room untouched"
        );

        let gen2 = reg(room.path(), "codex", Some("sess-2"), 2);
        registry.register(gen2.clone())?;
        assert!(registry_path(room.path()).is_file());
        assert_eq!(registry.active(LEADER_RECIPIENT), Some(&gen2));

        // Older generation than the stored one is refused and leaves generation 2 intact.
        let gen1 = reg(room.path(), "codex", Some("sess-1"), 1);
        assert_eq!(
            registry.register(gen1),
            Err(RegistrationError::StaleGeneration {
                attempted: 1,
                stored: 2,
            })
        );
        assert_eq!(registry.active(LEADER_RECIPIENT), Some(&gen2));

        // Late revoke of generation 1 does not revoke active generation 2.
        assert!(!registry.revoke(1)?);
        assert_eq!(registry.active(LEADER_RECIPIENT), Some(&gen2));

        // Reloading from disk preserves generation 2 and still refuses stale generation 1.
        let mut reloaded = Registry::load(room.path())?;
        assert_eq!(reloaded.active(LEADER_RECIPIENT), Some(&gen2));
        assert_eq!(
            reloaded.register(reg(room.path(), "codex", Some("sess-1"), 1)),
            Err(RegistrationError::StaleGeneration {
                attempted: 1,
                stored: 2,
            })
        );

        // Revoking generation 2 clears active registration and blocks re-registering <= 2.
        assert!(reloaded.revoke(2)?);
        assert_eq!(reloaded.active(LEADER_RECIPIENT), None);
        assert_eq!(
            reloaded.register(reg(room.path(), "codex", Some("sess-2"), 2)),
            Err(RegistrationError::RevokedGeneration { generation: 2 })
        );
        assert_eq!(
            reloaded.register(reg(room.path(), "codex", Some("sess-1"), 1)),
            Err(RegistrationError::StaleGeneration {
                attempted: 1,
                stored: 2,
            })
        );

        // Generation 3 succeeds after reload.
        let mut after_restart = Registry::load(room.path())?;
        let gen3 = reg(room.path(), "codex", Some("sess-3"), 3);
        after_restart.register(gen3.clone())?;
        assert_eq!(after_restart.active(LEADER_RECIPIENT), Some(&gen3));
        Ok(())
    }

    #[test]
    fn revoke_stops_initial_delivery_and_pending_retries() -> Result<()> {
        let room = tempfile::tempdir()?;
        let t0 = base_time();
        let transport = FakeTransport::with_outcomes([
            Err(Error::Transient("temporarily unavailable".into())),
            Ok(Accepted),
        ]);
        let mut watcher = Watcher::load(room.path())?;
        watcher.register(reg(room.path(), "codex", Some("sess-1"), 1))?;

        let wm = Watermark {
            unread: Some(1),
            acknowledged: 0,
        };
        watcher.tick(t0, wm, &transport)?;
        assert_eq!(transport.len(), 1);

        // Revoking generation 1 via a separate Registry handle stops the retry due at +5 s and
        // any delivery for newer mail.
        let mut external_registry = Registry::load(room.path())?;
        assert!(external_registry.revoke(1)?);

        assert!(
            watcher
                .tick(t0 + TimeDelta::seconds(5), wm, &transport)?
                .is_empty()
        );
        assert!(
            watcher
                .tick(
                    t0 + TimeDelta::seconds(10),
                    Watermark {
                        unread: Some(2),
                        acknowledged: 0,
                    },
                    &transport,
                )?
                .is_empty()
        );
        assert_eq!(transport.len(), 1);
        Ok(())
    }

    #[test]
    fn persists_pending_record_before_dispatch_and_keeps_pending_records_across_restart()
    -> Result<()> {
        let room = tempfile::tempdir()?;
        let room_path = room.path().to_path_buf();
        let t0 = base_time();

        // Inspect disk state FROM INSIDE Transport::deliver to verify pre-dispatch persistence.
        let inspect_room = room_path.clone();
        let pre_dispatch_probe = FakeTransport::with_hook(move |registration, id, _text| {
            let on_disk = read_records(&inspect_room).expect("deliveries.json persisted");
            let key = DeliveryKey::for_registration(registration, 1);
            let stored = on_disk
                .get(&key)
                .expect("Pending record written before Transport::deliver");
            assert_eq!(stored.state, DeliveryState::Pending);
            assert_eq!(stored.attempts, 0);
            assert_eq!(stored.delivery_id, id);
        });

        let mut watcher = Watcher::load(&room_path)?;
        let registration = reg(&room_path, "codex", Some("sess-durable"), 1);
        watcher.register(registration.clone())?;
        watcher.tick(
            t0,
            Watermark {
                unread: Some(1),
                acknowledged: 0,
            },
            &pre_dispatch_probe,
        )?;
        assert_eq!(pre_dispatch_probe.len(), 1);

        // Now mail 2 arrives while 1 is Accepted (creating Pending record 2 on disk), and mail 3
        // arrives in a second session that fails transiently (leaving Pending with attempts = 1).
        watcher.tick(
            t0 + TimeDelta::seconds(1),
            Watermark {
                unread: Some(2),
                acknowledged: 0,
            },
            &pre_dispatch_probe,
        )?;
        let key2 = DeliveryKey::for_registration(&registration, 2);
        assert_eq!(watcher.record(&key2).unwrap().state, DeliveryState::Pending);
        drop(watcher);

        // Simulate restart: reload Watcher from disk and confirm Pending record 2 survived.
        let mut reloaded = Watcher::load(&room_path)?;
        assert_eq!(
            reloaded.registry().active(LEADER_RECIPIENT),
            Some(&registration)
        );
        assert_eq!(
            reloaded.record(&key2).unwrap().state,
            DeliveryState::Pending
        );
        assert_eq!(reloaded.record(&key2).unwrap().attempts, 0);

        // Once watermark 1 is acknowledged, the reloaded watcher dispatches Pending watermark 2.
        let post_restart_transport = FakeTransport::accepting();
        let attempted = reloaded.tick(
            t0 + TimeDelta::seconds(2),
            Watermark {
                unread: Some(2),
                acknowledged: 1,
            },
            &post_restart_transport,
        )?;
        assert_eq!(attempted.len(), 1);
        assert_eq!(attempted[0].key, key2);
        assert_eq!(attempted[0].state, DeliveryState::Accepted);
        assert_eq!(post_restart_transport.len(), 1);
        Ok(())
    }

    #[test]
    fn suppresses_duplicates_for_same_session_and_delivers_to_new_session() -> Result<()> {
        let room = tempfile::tempdir()?;
        let t0 = base_time();
        let transport = FakeTransport::accepting();
        let mut watcher = Watcher::load(room.path())?;
        let s1_gen1 = reg(room.path(), "codex", Some("sess-a"), 1);
        watcher.register(s1_gen1.clone())?;

        let wm = Watermark {
            unread: Some(4),
            acknowledged: 0,
        };
        watcher.tick(t0, wm, &transport)?;
        assert_eq!(transport.len(), 1);
        let first_delivery_id = transport.calls()[0].delivery_id.clone();

        // Repeated ticks before retry backoff produce no duplicate notices.
        for offset in [1, 2, 3, 4] {
            assert!(
                watcher
                    .tick(t0 + TimeDelta::seconds(offset), wm, &transport)?
                    .is_empty()
            );
        }
        assert_eq!(transport.len(), 1);

        // Re-registering the exact same provider session id under a newer launch generation keeps
        // the same DeliveryKey/delivery_id and does not send a duplicate before retry is due.
        let s1_gen2 = reg(room.path(), "codex", Some("sess-a"), 2);
        watcher.register(s1_gen2)?;
        assert!(
            watcher
                .tick(t0 + TimeDelta::seconds(4), wm, &transport)?
                .is_empty()
        );
        assert_eq!(transport.len(), 1);

        // Switching to a different provider session id delivers to the new session immediately.
        let s2_gen3 = reg(room.path(), "codex", Some("sess-b"), 3);
        watcher.register(s2_gen3)?;
        let attempted = watcher.tick(t0 + TimeDelta::seconds(4), wm, &transport)?;
        assert_eq!(attempted.len(), 1);
        assert_eq!(transport.len(), 2);
        assert_eq!(transport.calls()[1].session_id.as_deref(), Some("sess-b"));
        assert_ne!(transport.calls()[1].delivery_id, first_delivery_id);
        Ok(())
    }

    #[test]
    fn claude_and_non_persistent_registrations_are_never_delivered_to() -> Result<()> {
        let room = tempfile::tempdir()?;
        let t0 = base_time();
        let transport = FakeTransport::accepting();
        let mut watcher = Watcher::load(room.path())?;
        let wm = Watermark {
            unread: Some(1),
            acknowledged: 0,
        };

        // Claude has WakeClass::Persistent, yet its own channel owns job/mail notices.
        let claude = reg(room.path(), "claude", Some("claude-sess"), 1);
        assert_eq!(claude.class, WakeClass::Persistent);
        watcher.register(claude)?;
        assert!(watcher.tick(t0, wm, &transport)?.is_empty());
        assert!(watcher.records().is_empty());
        assert_eq!(transport.len(), 0);

        // Recurring, CompletionBased and Unavailable classes are also ignored by the planner.
        for (generation, program, expected_class) in [
            (2, "claude-code", WakeClass::Unavailable),
            (3, "agy", WakeClass::Recurring),
            (4, "copilot", WakeClass::Recurring),
            (5, "devin", WakeClass::CompletionBased),
            (6, "cursor", WakeClass::Unavailable),
        ] {
            let mut registration = reg(room.path(), program, Some("sess"), generation);
            assert_eq!(registration.class, expected_class, "{program}");
            if program == "claude-code" {
                // Even if marked Persistent explicitly, Claude's channel still owns it.
                registration.class = WakeClass::Persistent;
            }
            watcher.register(registration)?;
            assert!(watcher.tick(t0, wm, &transport)?.is_empty(), "{program}");
            assert!(watcher.records().is_empty(), "{program}");
            assert_eq!(transport.len(), 0, "{program}");
        }

        // OpenCode is Persistent and not channel-owned, so once registered it is planned.
        watcher.register(reg(room.path(), "opencode", Some("oc-sess"), 7))?;
        let attempted = watcher.tick(t0, wm, &transport)?;
        assert_eq!(attempted.len(), 1);
        assert_eq!(transport.len(), 1);
        assert_eq!(transport.calls()[0].program, "opencode");
        Ok(())
    }
}
