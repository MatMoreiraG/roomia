//! Wire protocol for one broker and one plugin process. Each message is a
//! four-byte little-endian payload length followed by one postcard value.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, Read, Write};
use std::path::PathBuf;

use serde::{Deserialize, Serialize, de::DeserializeOwned};

pub const MAX_FRAME_BYTES: usize = 9 * 1024 * 1024;
pub const MAX_NET_REQUEST_BODY_BYTES: usize = 1024 * 1024;
pub const MAX_NET_HEAD_BYTES: usize = 64 * 1024;
pub const API_VERSION: &str = "0.1.0";

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub enum Request {
    Load(Load),
    Call(Call),
    BrokeredLoad(Load),
    ImportResult(Result<ImportValue, HostError>),
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Load {
    /// The installed component path, verified by the broker before launch.
    pub component_path: PathBuf,
    pub plugin_id: String,
    pub api: String,
    pub limits: Limits,
    /// Step 0 capabilities from the validated manifest's permissions.
    pub declared: BTreeSet<Capability>,
    /// The broker's effective grants for this session.
    pub granted: BTreeSet<Capability>,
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
    SettingsGet(String),
    SettingsKeys,
    TimerSetInterval,
    TimerClear,
    NetFetch(NetRequest),
    StorageGet(String),
    StorageSet(String, Vec<u8>),
    StorageDelete(String),
    StorageList(String),
    SecretGet(String),
    Room,
    Jobs(u16),
    Quotas,
    NetFetchOversized {
        method: String,
        url: String,
        body_bytes: u64,
    },
}

impl Import {
    pub fn capability(&self) -> Capability {
        match self {
            Self::SettingsGet(_) | Self::SettingsKeys => Capability::Settings,
            Self::TimerSetInterval | Self::TimerClear => Capability::Timer,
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
            Self::TimerSetInterval => "timer.set-interval",
            Self::TimerClear => "timer.clear",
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
    Keys(Vec<String>),
    Bytes(Option<Vec<u8>>),
    Secret(Secret),
    Room(RoomInfo),
    Jobs(Vec<Job>),
    Quotas(Vec<Quota>),
    NetResponse(NetResponse),
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct NetRequest {
    pub method: String,
    pub url: String,
    pub headers: Vec<(String, String)>,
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
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

#[derive(PartialEq, Serialize, Deserialize)]
pub struct Secret(pub String);

impl fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Secret([redacted])")
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoomInfo {
    pub name: String,
    pub chairs_busy: u8,
    pub chairs_total: u8,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Job {
    pub id: String,
    pub agent: String,
    pub status: String,
    pub started_ms: u64,
    pub finished_ms: Option<u64>,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quota {
    pub account: String,
    pub window: String,
    pub used_percent: u8,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Value {
    Str(String),
    Int(i64),
    Float(f64),
    Boolean(bool),
    List(Vec<String>),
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
    Granted(String),
    Revoked(String),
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

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Activity {
    pub logs: Vec<Log>,
    pub denied: BTreeMap<Capability, u64>,
    /// The active timer IDs and intervals in milliseconds after this call.
    /// The broker schedules these and sends timer events.
    pub timers: BTreeMap<u32, u32>,
}

#[derive(Debug, PartialEq, Serialize, Deserialize)]
pub struct Log {
    pub level: Level,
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
    UndeclaredImport(String),
    UnsupportedApi(String),
    Denied(Capability),
    Limit(Limit),
    Invalid(String),
    Guest(String),
    Trap(String),
    Load(String),
    Unavailable(Capability),
    CapabilityLimit(String),
    Failed(String),
    DeniedWithReason(String),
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
pub fn read_frame<T: DeserializeOwned>(reader: &mut impl Read) -> io::Result<Option<T>> {
    let mut header = [0; 4];
    match reader.read_exact(&mut header[..1]) {
        Ok(()) => reader.read_exact(&mut header[1..])?,
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let len = u32::from_le_bytes(header) as usize;
    if len > MAX_FRAME_BYTES {
        return Err(invalid_data("frame exceeds 9 MiB"));
    }

    let mut bytes = vec![0; len];
    reader.read_exact(&mut bytes)?;
    let (value, rest) = postcard::take_from_bytes(&bytes).map_err(invalid_data)?;
    if !rest.is_empty() {
        return Err(invalid_data("trailing bytes in frame"));
    }
    Ok(Some(value))
}

pub fn write_frame<T: Serialize>(writer: &mut impl Write, value: &T) -> io::Result<()> {
    let len = postcard::experimental::serialized_size(value).map_err(invalid_data)?;
    if len > MAX_FRAME_BYTES {
        return Err(invalid_data("frame exceeds 9 MiB"));
    }

    let mut bytes = vec![0; len];
    let bytes = postcard::to_slice(value, &mut bytes).map_err(invalid_data)?;
    writer.write_all(&(bytes.len() as u32).to_le_bytes())?;
    writer.write_all(bytes)?;
    writer.flush()
}

fn invalid_data(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round_trip<T: Serialize + DeserializeOwned + PartialEq + fmt::Debug>(value: T) {
        let mut bytes = Vec::new();
        write_frame(&mut bytes, &value).unwrap();
        assert_eq!(read_frame(&mut bytes.as_slice()).unwrap(), Some(value));
    }

    #[test]
    fn common_capability_imports_and_replies_round_trip() {
        for (call, reply) in [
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
    }

    #[test]
    fn net_frames_carry_the_request_and_an_eight_mib_response() {
        round_trip(Response::Import(Import::NetFetch(NetRequest {
            method: "GET".into(),
            url: "https://example.com/".into(),
            headers: Vec::new(),
            body: Vec::new(),
        })));
        round_trip(Request::ImportResult(Ok(ImportValue::NetResponse(
            NetResponse {
                status: 200,
                headers: vec![("content-type".into(), "application/octet-stream".into())],
                body: vec![0; 8 * 1024 * 1024],
            },
        ))));
    }
}
