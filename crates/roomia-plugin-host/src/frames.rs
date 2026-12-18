//! Wire protocol for one broker and one plugin process. Each message is a
//! four-byte little-endian payload length followed by one postcard value.
//!
//! This is the only place the frame caps are set. Each direction has one cap,
//! checked on the length prefix before the payload is read or allocated.
//! Decoding also bounds every list and string inside a frame.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize, de::DeserializeOwned};

const MIB: usize = 1024 * 1024;
/// Broker to runtime (`Request`): a `net.fetch` response body of 8 MiB and its
/// head, with room for the `Load` frame's settings.
pub const MAX_REQUEST_FRAME_BYTES: usize = 9 * MIB;
/// Runtime to broker (`Response`): a `net.fetch` request, a `storage.set`, or
/// the logs of one call.
pub const MAX_RESPONSE_FRAME_BYTES: usize = 2 * MIB;
pub const MAX_NET_REQUEST_BODY_BYTES: usize = MIB;
pub const MAX_NET_RESPONSE_BODY_BYTES: usize = 8 * MIB;
pub const MAX_NET_HEAD_BYTES: usize = 64 * 1024;
/// Each header counts at least four bytes toward the head.
pub const MAX_NET_HEADERS: usize = MAX_NET_HEAD_BYTES / 4;
pub const MAX_STRING_BYTES: usize = 64 * 1024;
pub const MAX_STORAGE_KEY_BYTES: usize = 256;
pub const MAX_STORAGE_VALUE_BYTES: usize = MIB;
/// Settings come from files of at most 64 KiB, which hold no more than these.
pub const MAX_SETTINGS: usize = 16 * 1024;
pub const MAX_SETTING_LIST_ITEMS: usize = 32 * 1024;
/// Keys in one `settings.keys` or `storage.list` reply.
pub const MAX_KEYS: usize = MAX_SETTINGS;
pub const MAX_JOBS: usize = u16::MAX as usize;
pub const MAX_QUOTAS: usize = 1024;
pub const MAX_LOGS_PER_CALL: usize = 256;
pub const MAX_LOG_MESSAGE_BYTES: usize = 4 * 1024;
pub const API_VERSION: &str = "0.1.0";

/// One direction of the protocol and its frame cap.
pub trait Frame: Serialize + DeserializeOwned {
    const MAX_BYTES: usize;

    fn starts_import(&self) -> bool {
        false
    }

    fn is_import_result(&self) -> bool {
        false
    }
}

impl Frame for Request {
    const MAX_BYTES: usize = MAX_REQUEST_FRAME_BYTES;

    fn is_import_result(&self) -> bool {
        matches!(self, Self::ImportResult(_))
    }
}

impl Frame for Response {
    const MAX_BYTES: usize = MAX_RESPONSE_FRAME_BYTES;

    fn starts_import(&self) -> bool {
        matches!(self, Self::Import(_))
    }
}

// The broker handles one import synchronously on the thread that read it.
// A new read discards any abandoned measurement. Only the next reply can use it.
thread_local! {
    static IMPORT_WAIT: Cell<Option<Duration>> = const { Cell::new(None) };
}

/// Measure only a trusted broker prompt or fetch, including its error paths.
#[must_use]
pub struct BrokerWait(Instant);

impl BrokerWait {
    pub fn start() -> Self {
        Self(Instant::now())
    }
}

impl Drop for BrokerWait {
    fn drop(&mut self) {
        if let Some(wait) = IMPORT_WAIT.get() {
            IMPORT_WAIT.set(wait.checked_add(self.0.elapsed()));
        }
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum Request {
    Load(Load),
    Call(Call),
    BrokeredLoad(Load),
    /// On the wire this frame is a tuple of the request and the broker's
    /// accumulated wait in nanoseconds. The guest cannot supply that field.
    ImportResult(Result<ImportValue, HostError>),
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Load {
    /// The installed component path, verified by the broker before launch.
    #[serde(deserialize_with = "bounded::path")]
    pub component_path: PathBuf,
    #[serde(deserialize_with = "bounded::string")]
    pub plugin_id: String,
    #[serde(deserialize_with = "bounded::string")]
    pub api: String,
    pub limits: Limits,
    /// Step 0 capabilities from the validated manifest's permissions.
    #[serde(deserialize_with = "bounded::capabilities")]
    pub declared: BTreeSet<Capability>,
    /// The broker's effective grants for this session.
    #[serde(deserialize_with = "bounded::capabilities")]
    pub granted: BTreeSet<Capability>,
    #[serde(deserialize_with = "bounded::settings")]
    pub settings: BTreeMap<String, Value>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    pub memory_mib: u64,
    pub call_ms: u64,
    /// The broker supplies the fuel budget for each export (and for instantiation).
    pub fuel_per_call: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Capability {
    Settings,
    Timer,
    Net,
    Storage,
    Secrets,
    RoomStatus,
}

/// The number of `Capability` variants.
const CAPABILITY_COUNT: usize = 6;

impl Capability {
    pub fn permission(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::Timer => "timer",
            Self::Net => "net",
            Self::Storage => "storage",
            Self::Secrets => "secrets",
            Self::RoomStatus => "room-status",
        }
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum Import {
    SettingsGet(#[serde(deserialize_with = "bounded::string")] String),
    SettingsKeys,
    /// Ask the broker to send `timer` events for this id every `ms` milliseconds.
    /// The broker keeps the timer table and applies its limits.
    TimerSet {
        id: u32,
        ms: u32,
    },
    TimerClear(u32),
    NetFetch(NetRequest),
    StorageGet(#[serde(deserialize_with = "bounded::storage_key")] String),
    StorageSet(
        #[serde(deserialize_with = "bounded::storage_key")] String,
        #[serde(deserialize_with = "bounded::storage_value")] Vec<u8>,
    ),
    StorageDelete(#[serde(deserialize_with = "bounded::storage_key")] String),
    StorageList(#[serde(deserialize_with = "bounded::storage_key")] String),
    SecretGet(#[serde(deserialize_with = "bounded::string")] String),
    Room,
    Jobs(u16),
    Quotas,
    NetFetchOversized {
        #[serde(deserialize_with = "bounded::string")]
        method: String,
        #[serde(deserialize_with = "bounded::string")]
        url: String,
        body_bytes: u64,
    },
}

impl Import {
    pub fn capability(&self) -> Capability {
        match self {
            Self::SettingsGet(_) | Self::SettingsKeys => Capability::Settings,
            Self::TimerSet { .. } | Self::TimerClear(_) => Capability::Timer,
            Self::NetFetch(_) | Self::NetFetchOversized { .. } => Capability::Net,
            Self::StorageGet(_)
            | Self::StorageSet(..)
            | Self::StorageDelete(_)
            | Self::StorageList(_) => Capability::Storage,
            Self::SecretGet(_) => Capability::Secrets,
            Self::Room | Self::Jobs(_) | Self::Quotas => Capability::RoomStatus,
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::SettingsGet(_) => "settings.get",
            Self::SettingsKeys => "settings.keys",
            Self::TimerSet { .. } => "timer.set-interval",
            Self::TimerClear(_) => "timer.clear",
            Self::NetFetch(_) | Self::NetFetchOversized { .. } => "net.fetch",
            Self::StorageGet(_) => "storage.get",
            Self::StorageSet(..) => "storage.set",
            Self::StorageDelete(_) => "storage.delete",
            Self::StorageList(_) => "storage.list",
            Self::SecretGet(_) => "secrets.get",
            Self::Room => "room-status.room",
            Self::Jobs(_) => "room-status.jobs",
            Self::Quotas => "room-status.quotas",
        }
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum ImportValue {
    Unit,
    Setting(Option<Value>),
    Keys(#[serde(deserialize_with = "bounded::keys")] Vec<String>),
    Bytes(#[serde(deserialize_with = "bounded::storage_value_option")] Option<Vec<u8>>),
    Secret(Secret),
    Room(RoomInfo),
    Jobs(#[serde(deserialize_with = "bounded::jobs")] Vec<Job>),
    Quotas(#[serde(deserialize_with = "bounded::quotas")] Vec<Quota>),
    NetResponse(NetResponse),
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct NetRequest {
    #[serde(deserialize_with = "bounded::string")]
    pub method: String,
    #[serde(deserialize_with = "bounded::string")]
    pub url: String,
    #[serde(deserialize_with = "bounded::headers")]
    pub headers: Vec<(String, String)>,
    #[serde(deserialize_with = "bounded::request_body")]
    pub body: Vec<u8>,
}

impl NetRequest {
    pub fn has_oversized_head(&self) -> bool {
        self.headers.iter().fold(
            self.method.len().saturating_add(self.url.len()),
            |size, (name, value)| {
                size.saturating_add(name.len())
                    .saturating_add(value.len())
                    .saturating_add(4)
            },
        ) > MAX_NET_HEAD_BYTES
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct NetResponse {
    pub status: u16,
    #[serde(deserialize_with = "bounded::headers")]
    pub headers: Vec<(String, String)>,
    #[serde(deserialize_with = "bounded::response_body")]
    pub body: Vec<u8>,
}

#[derive(PartialEq, Serialize, Deserialize)]
pub struct Secret(#[serde(deserialize_with = "bounded::string")] pub String);

impl fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Secret([redacted])")
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomInfo {
    #[serde(deserialize_with = "bounded::string")]
    pub name: String,
    pub chairs_busy: u8,
    pub chairs_total: u8,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    #[serde(deserialize_with = "bounded::string")]
    pub id: String,
    #[serde(deserialize_with = "bounded::string")]
    pub agent: String,
    #[serde(deserialize_with = "bounded::string")]
    pub status: String,
    pub started_ms: u64,
    pub finished_ms: Option<u64>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quota {
    #[serde(deserialize_with = "bounded::string")]
    pub account: String,
    #[serde(deserialize_with = "bounded::string")]
    pub window: String,
    pub used_percent: u8,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Value {
    Str(#[serde(deserialize_with = "bounded::string")] String),
    Int(i64),
    Float(f64),
    Boolean(bool),
    List(#[serde(deserialize_with = "bounded::setting_list")] Vec<String>),
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum Call {
    Init,
    OnEvent(Event),
    Shutdown,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum Event {
    Timer(u32),
    RoomChanged,
    SettingsChanged,
    Granted(#[serde(deserialize_with = "bounded::string")] String),
    Revoked(#[serde(deserialize_with = "bounded::string")] String),
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum Response {
    Loaded(Result<Activity, LoadFailure>),
    Called(CallReply),
    Import(Import),
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct LoadFailure {
    pub error: HostError,
    pub activity: Activity,
}

impl From<HostError> for LoadFailure {
    fn from(error: HostError) -> Self {
        Self {
            error,
            activity: Activity::default(),
        }
    }
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct CallReply {
    pub result: Result<(), HostError>,
    pub activity: Activity,
}

/// What the runtime saw during one call. Timers are not here: the broker
/// keeps the timer table from the runtime's `TimerSet` and `TimerClear` imports.
#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Activity {
    #[serde(deserialize_with = "bounded::logs")]
    pub logs: Vec<Log>,
    #[serde(deserialize_with = "bounded::denied")]
    pub denied: BTreeMap<Capability, u64>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Log {
    pub level: Level,
    #[serde(deserialize_with = "bounded::log_message")]
    pub message: String,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum Level {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum HostError {
    UndeclaredImport(#[serde(deserialize_with = "bounded::string")] String),
    UnsupportedApi(#[serde(deserialize_with = "bounded::string")] String),
    Denied(Capability),
    Limit(Limit),
    Invalid(#[serde(deserialize_with = "bounded::string")] String),
    Guest(#[serde(deserialize_with = "bounded::string")] String),
    Trap(#[serde(deserialize_with = "bounded::string")] String),
    Load(#[serde(deserialize_with = "bounded::string")] String),
    Unavailable(Capability),
    CapabilityLimit(#[serde(deserialize_with = "bounded::string")] String),
    Failed(#[serde(deserialize_with = "bounded::string")] String),
    DeniedWithReason(#[serde(deserialize_with = "bounded::string")] String),
}

impl fmt::Display for HostError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UndeclaredImport(name) => {
                write!(formatter, "undeclared component import {name:?}")
            }
            Self::UnsupportedApi(api) => write!(
                formatter,
                "unsupported plugin API {api:?}, supported API is {API_VERSION}"
            ),
            Self::Denied(capability) => {
                write!(formatter, "{} capability denied", capability.permission())
            }
            Self::Unavailable(capability) => write!(
                formatter,
                "{} capability unavailable",
                capability.permission()
            ),
            Self::Limit(limit) => write!(formatter, "{limit:?} limit exceeded"),
            Self::Invalid(message)
            | Self::DeniedWithReason(message)
            | Self::CapabilityLimit(message)
            | Self::Failed(message)
            | Self::Guest(message)
            | Self::Trap(message)
            | Self::Load(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for HostError {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Limit {
    Fuel,
    Deadline,
    Memory,
    CallDepth,
    Table,
}

/// Returns `None` only for EOF at a frame boundary.
pub fn read_frame<T: Frame>(reader: &mut impl Read) -> io::Result<Option<T>> {
    Ok(read_frame_with_wait(reader)?.map(|(frame, _)| frame))
}

pub(crate) fn read_frame_with_wait<T: Frame>(
    reader: &mut impl Read,
) -> io::Result<Option<(T, Duration)>> {
    IMPORT_WAIT.set(None);
    let mut header = [0; 4];
    match reader.read_exact(&mut header[..1]) {
        Ok(()) => reader.read_exact(&mut header[1..])?,
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let len = u32::from_le_bytes(header) as usize;
    if len > T::MAX_BYTES {
        return Err(oversized::<T>());
    }

    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes)?;
    let (value, rest) = postcard::take_from_bytes::<T>(&bytes).map_err(invalid_data)?;
    let (wait_ns, rest) = if value.is_import_result() {
        postcard::take_from_bytes::<u64>(rest).map_err(invalid_data)?
    } else {
        (0, rest)
    };
    if !rest.is_empty() {
        return Err(invalid_data("trailing bytes in frame"));
    }
    if value.starts_import() {
        IMPORT_WAIT.set(Some(Duration::ZERO));
    }
    Ok(Some((value, Duration::from_nanos(wait_ns))))
}

pub fn write_frame<T: Frame>(writer: &mut impl Write, value: &T) -> io::Result<()> {
    let wait = IMPORT_WAIT.take().unwrap_or_default();
    if value.is_import_result() {
        let nanos = u64::try_from(wait.as_nanos()).map_err(invalid_data)?;
        return write_payload::<T>(writer, &(value, nanos));
    }
    write_payload::<T>(writer, value)
}

fn write_payload<T: Frame>(writer: &mut impl Write, value: &impl Serialize) -> io::Result<()> {
    let len = postcard::experimental::serialized_size(value).map_err(invalid_data)?;
    if len > T::MAX_BYTES {
        return Err(oversized::<T>());
    }

    let mut bytes = vec![0; len];
    let bytes = postcard::to_slice(value, &mut bytes).map_err(invalid_data)?;
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(bytes)?;
    writer.flush()
}

fn oversized<T: Frame>() -> io::Error {
    invalid_data(format!("frame exceeds {} MiB", T::MAX_BYTES / MIB))
}

fn invalid_data(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

/// Length-checked decoders for the fields above. Postcard reads a length
/// before the items. These check it against the field's limit, and against
/// the bytes left in the frame, before anything is allocated.
mod bounded {
    use std::collections::{BTreeMap, BTreeSet};
    use std::fmt;
    use std::marker::PhantomData;
    use std::path::PathBuf;

    use serde::de::{self, Deserialize, Deserializer, SeqAccess, Visitor};

    use super::{
        CAPABILITY_COUNT, Capability, Job, Log, MAX_JOBS, MAX_KEYS, MAX_LOG_MESSAGE_BYTES,
        MAX_LOGS_PER_CALL, MAX_NET_HEAD_BYTES, MAX_NET_HEADERS, MAX_NET_REQUEST_BODY_BYTES,
        MAX_NET_RESPONSE_BODY_BYTES, MAX_QUOTAS, MAX_SETTING_LIST_ITEMS, MAX_SETTINGS,
        MAX_STORAGE_KEY_BYTES, MAX_STORAGE_VALUE_BYTES, MAX_STRING_BYTES, Quota, Value,
    };

    /// A string of at most `MAX` bytes. Postcard borrows it from the frame,
    /// so the check comes before the copy.
    struct Str<const MAX: usize>(String);

    struct StrVisitor<const MAX: usize>;

    impl<'de, const MAX: usize> Visitor<'de> for StrVisitor<MAX> {
        type Value = Str<MAX>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "a string of at most {MAX} bytes")
        }

        fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
            if value.len() > MAX {
                return Err(E::invalid_length(value.len(), &self));
            }
            Ok(Str(value.to_owned()))
        }
    }

    impl<'de, const MAX: usize> Deserialize<'de> for Str<MAX> {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_str(StrVisitor::<MAX>)
        }
    }

    /// A list of at most `MAX` items.
    struct List<T, const MAX: usize>(Vec<T>);

    struct ListVisitor<T, const MAX: usize>(PhantomData<T>);

    impl<'de, T: Deserialize<'de>, const MAX: usize> Visitor<'de> for ListVisitor<T, MAX> {
        type Value = List<T, MAX>;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(formatter, "a list of at most {MAX} items")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
            // Postcard gives no size hint when the length is larger than the
            // bytes left in the frame.
            let Some(len) = seq.size_hint() else {
                return Err(de::Error::custom("list length exceeds the frame"));
            };
            if len > MAX {
                return Err(de::Error::invalid_length(len, &self));
            }
            let mut items = Vec::with_capacity(len);
            while let Some(item) = seq.next_element()? {
                if items.len() == MAX {
                    return Err(de::Error::invalid_length(MAX + 1, &self));
                }
                items.push(item);
            }
            Ok(List(items))
        }
    }

    impl<'de, T: Deserialize<'de>, const MAX: usize> Deserialize<'de> for List<T, MAX> {
        fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
            deserializer.deserialize_seq(ListVisitor::<T, MAX>(PhantomData))
        }
    }

    type Header = (Str<MAX_NET_HEAD_BYTES>, Str<MAX_NET_HEAD_BYTES>);

    pub(super) fn string<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        Ok(Str::<MAX_STRING_BYTES>::deserialize(d)?.0)
    }

    pub(super) fn path<'de, D: Deserializer<'de>>(d: D) -> Result<PathBuf, D::Error> {
        Ok(Str::<MAX_STRING_BYTES>::deserialize(d)?.0.into())
    }

    pub(super) fn storage_key<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        Ok(Str::<MAX_STORAGE_KEY_BYTES>::deserialize(d)?.0)
    }

    pub(super) fn log_message<'de, D: Deserializer<'de>>(d: D) -> Result<String, D::Error> {
        Ok(Str::<MAX_LOG_MESSAGE_BYTES>::deserialize(d)?.0)
    }

    pub(super) fn keys<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
        strings::<D, MAX_KEYS>(d)
    }

    pub(super) fn setting_list<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<String>, D::Error> {
        strings::<D, MAX_SETTING_LIST_ITEMS>(d)
    }

    fn strings<'de, D: Deserializer<'de>, const MAX: usize>(d: D) -> Result<Vec<String>, D::Error> {
        let list = List::<Str<MAX_STRING_BYTES>, MAX>::deserialize(d)?;
        Ok(list.0.into_iter().map(|item| item.0).collect())
    }

    pub(super) fn headers<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Vec<(String, String)>, D::Error> {
        let list = List::<Header, MAX_NET_HEADERS>::deserialize(d)?;
        Ok(list
            .0
            .into_iter()
            .map(|(name, value)| (name.0, value.0))
            .collect())
    }

    pub(super) fn request_body<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        Ok(List::<u8, MAX_NET_REQUEST_BODY_BYTES>::deserialize(d)?.0)
    }

    pub(super) fn response_body<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        Ok(List::<u8, MAX_NET_RESPONSE_BODY_BYTES>::deserialize(d)?.0)
    }

    pub(super) fn storage_value<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        Ok(List::<u8, MAX_STORAGE_VALUE_BYTES>::deserialize(d)?.0)
    }

    pub(super) fn storage_value_option<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<Option<Vec<u8>>, D::Error> {
        let value = Option::<List<u8, MAX_STORAGE_VALUE_BYTES>>::deserialize(d)?;
        Ok(value.map(|value| value.0))
    }

    pub(super) fn jobs<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Job>, D::Error> {
        Ok(List::<Job, MAX_JOBS>::deserialize(d)?.0)
    }

    pub(super) fn quotas<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Quota>, D::Error> {
        Ok(List::<Quota, MAX_QUOTAS>::deserialize(d)?.0)
    }

    pub(super) fn logs<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<Log>, D::Error> {
        Ok(List::<Log, MAX_LOGS_PER_CALL>::deserialize(d)?.0)
    }

    pub(super) fn capabilities<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeSet<Capability>, D::Error> {
        let list = List::<Capability, CAPABILITY_COUNT>::deserialize(d)?;
        Ok(list.0.into_iter().collect())
    }

    // Postcard writes a map as its length and then each key and value: the
    // same bytes as a list of pairs. Reading maps as lists checks the length
    // against the bytes left in the frame, which postcard's map reader does not.

    pub(super) fn settings<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<String, Value>, D::Error> {
        let pairs = List::<(Str<MAX_STRING_BYTES>, Value), MAX_SETTINGS>::deserialize(d)?;
        Ok(pairs
            .0
            .into_iter()
            .map(|(key, value)| (key.0, value))
            .collect())
    }

    pub(super) fn denied<'de, D: Deserializer<'de>>(
        d: D,
    ) -> Result<BTreeMap<Capability, u64>, D::Error> {
        let pairs = List::<(Capability, u64), CAPABILITY_COUNT>::deserialize(d)?;
        Ok(pairs.0.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T: Frame + PartialEq + fmt::Debug>(value: T) {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &value).unwrap();
        assert_eq!(read_frame(&mut bytes.as_slice()).unwrap(), Some(value));
    }

    fn refused<T: Frame + fmt::Debug>(value: &T) {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, value).unwrap();
        assert_eq!(
            read_frame::<T>(&mut bytes.as_slice()).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    fn read_prefix<T: Frame + fmt::Debug>(len: usize) -> io::Error {
        let mut input = io::Cursor::new((len as u32).to_le_bytes());
        let error = read_frame::<T>(&mut input).unwrap_err();
        assert_eq!(input.position(), 4);
        error
    }

    #[test]
    fn broker_wait_accumulates_only_for_the_current_import() {
        let mut input = Vec::new();
        write_frame(&mut input, &Response::Import(Import::Jobs(1))).unwrap();
        let mut input = input.as_slice();
        read_frame::<Response>(&mut input).unwrap().unwrap();
        for _ in 0..2 {
            let _wait = BrokerWait::start();
            std::thread::sleep(Duration::from_millis(5));
        }
        let reply = Request::ImportResult(Err(HostError::Denied(Capability::RoomStatus)));
        let mut output = Vec::new();
        write_frame(&mut output, &reply).unwrap();
        write_frame(&mut output, &reply).unwrap();
        let mut output = output.as_slice();
        let (first, wait) = read_frame_with_wait::<Request>(&mut output)
            .unwrap()
            .unwrap();
        assert_eq!(first, reply);
        assert!(wait >= Duration::from_millis(10));
        assert_eq!(
            read_frame_with_wait(&mut output).unwrap(),
            Some((reply, Duration::ZERO))
        );
    }

    #[test]
    fn import_result_requires_exactly_one_wait_duration() {
        let reply = Request::ImportResult(Ok(ImportValue::Unit));
        let mut missing = Vec::new();
        write_payload::<Request>(&mut missing, &reply).unwrap();
        let mut extra = Vec::new();
        write_payload::<Request>(&mut extra, &(&reply, 1_u64, 2_u64)).unwrap();
        for bytes in [missing, extra] {
            assert_eq!(
                read_frame::<Request>(&mut bytes.as_slice())
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::InvalidData
            );
        }
    }

    #[test]
    fn common_capability_imports_and_replies_round_trip() {
        for (call, reply) in [
            (Import::TimerSet { id: 1, ms: 1_000 }, ImportValue::Unit),
            (Import::TimerClear(1), ImportValue::Unit),
            (
                Import::StorageGet("data".into()),
                ImportValue::Bytes(Some(vec![0, 255])),
            ),
            (
                Import::StorageSet("data".into(), vec![0, 255]),
                ImportValue::Unit,
            ),
            (Import::StorageDelete("data".into()), ImportValue::Unit),
            (
                Import::StorageList("prefix".into()),
                ImportValue::Keys(vec!["prefix".into()]),
            ),
            (
                Import::SecretGet("token".into()),
                ImportValue::Secret(Secret("sample".into())),
            ),
            (
                Import::Room,
                ImportValue::Room(RoomInfo {
                    name: "room".into(),
                    chairs_busy: 1,
                    chairs_total: 2,
                }),
            ),
            (
                Import::Jobs(5),
                ImportValue::Jobs(vec![Job {
                    id: "job".into(),
                    agent: "agent".into(),
                    status: "done".into(),
                    started_ms: 2,
                    finished_ms: Some(3),
                }]),
            ),
            (
                Import::Quotas,
                ImportValue::Quotas(vec![Quota {
                    account: "account".into(),
                    window: "daily".into(),
                    used_percent: 30,
                }]),
            ),
        ] {
            round_trip(Request::ImportResult(Err(HostError::Denied(
                call.capability(),
            ))));
            round_trip(Response::Import(call));
            round_trip(Request::ImportResult(Ok(reply)));
        }
        round_trip(Request::ImportResult(Err(HostError::CapabilityLimit(
            "limit".into(),
        ))));
        round_trip(Request::ImportResult(Err(HostError::Failed(
            "failed".into(),
        ))));
        round_trip(Request::Load(Load {
            component_path: "plugin.wasm".into(),
            plugin_id: "hello".into(),
            api: API_VERSION.into(),
            limits: Limits {
                memory_mib: 1,
                call_ms: 50,
                fuel_per_call: 1,
            },
            declared: BTreeSet::from([Capability::Settings, Capability::Timer]),
            granted: BTreeSet::from([Capability::Settings]),
            settings: BTreeMap::from([
                ("name".into(), Value::Str("Roomia".into())),
                ("tags".into(), Value::List(vec!["a".into(), "b".into()])),
                ("size".into(), Value::Int(2)),
            ]),
        }));
        round_trip(Response::Called(CallReply {
            result: Ok(()),
            activity: Activity {
                logs: vec![Log {
                    level: Level::Info,
                    message: "hello".into(),
                }],
                denied: BTreeMap::from([(Capability::Timer, 2), (Capability::Net, 1)]),
            },
        }));
    }

    #[test]
    fn net_frames_carry_the_request_and_an_eight_mib_response() {
        round_trip(Response::Import(Import::NetFetch(NetRequest {
            method: "GET".into(),
            url: "https://example.com/".into(),
            headers: Vec::new(),
            body: vec![0; MAX_NET_REQUEST_BODY_BYTES],
        })));
        round_trip(Request::ImportResult(Ok(ImportValue::NetResponse(
            NetResponse {
                status: 200,
                headers: vec![("content-type".into(), "application/octet-stream".into())],
                body: vec![0; MAX_NET_RESPONSE_BODY_BYTES],
            },
        ))));
    }

    #[test]
    fn each_direction_refuses_a_frame_over_its_own_cap() {
        // The prefix alone is refused; the payload is never read.
        let error = read_prefix::<Request>(MAX_REQUEST_FRAME_BYTES + 1);
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "frame exceeds 9 MiB");
        let error = read_prefix::<Response>(MAX_RESPONSE_FRAME_BYTES + 1);
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(error.to_string(), "frame exceeds 2 MiB");
        // A 3 MiB prefix passes the broker-to-runtime cap and then lacks its
        // payload, but runtime to broker it is refused at once.
        let three_mib = 3 * MIB;
        let mut input = io::Cursor::new((three_mib as u32).to_le_bytes());
        assert_eq!(
            read_frame::<Request>(&mut input).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
        assert_eq!(
            read_prefix::<Response>(three_mib).to_string(),
            "frame exceeds 2 MiB"
        );

        let mut output = Vec::new();
        let error = write_frame(
            &mut output,
            &Response::Import(Import::StorageSet(
                "key".into(),
                vec![0; MAX_RESPONSE_FRAME_BYTES],
            )),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "frame exceeds 2 MiB");
        let error = write_frame(
            &mut output,
            &Request::ImportResult(Ok(ImportValue::NetResponse(NetResponse {
                status: 200,
                headers: Vec::new(),
                body: vec![0; MAX_REQUEST_FRAME_BYTES],
            }))),
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "frame exceeds 9 MiB");
        assert!(output.is_empty());
    }

    #[test]
    fn lists_and_strings_longer_than_their_bound_are_refused() {
        let called = |count| {
            Response::Called(CallReply {
                result: Ok(()),
                activity: Activity {
                    logs: (0..count)
                        .map(|_| Log {
                            level: Level::Info,
                            message: "x".into(),
                        })
                        .collect(),
                    denied: BTreeMap::new(),
                },
            })
        };
        round_trip(called(MAX_LOGS_PER_CALL));
        refused(&called(MAX_LOGS_PER_CALL + 1));

        let keys = |count| Request::ImportResult(Ok(ImportValue::Keys(vec![String::new(); count])));
        round_trip(keys(MAX_KEYS));
        refused(&keys(MAX_KEYS + 1));

        let value = |len| Request::ImportResult(Ok(ImportValue::Bytes(Some(vec![0; len]))));
        round_trip(value(MAX_STORAGE_VALUE_BYTES));
        refused(&value(MAX_STORAGE_VALUE_BYTES + 1));

        let key = "k".repeat(MAX_STORAGE_KEY_BYTES);
        round_trip(Response::Import(Import::StorageGet(key.clone())));
        refused(&Response::Import(Import::StorageGet(key + "k")));

        let log = Log {
            level: Level::Warn,
            message: "m".repeat(MAX_LOG_MESSAGE_BYTES + 1),
        };
        refused(&Response::Called(CallReply {
            result: Ok(()),
            activity: Activity {
                logs: vec![log],
                denied: BTreeMap::new(),
            },
        }));

        // ImportResult, Ok, Keys, then a length of 100 with no bytes left.
        assert_eq!(
            read_frame::<Request>(&mut &[4, 0, 0, 0, 3, 0, 2, 100][..])
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );
    }
}
