use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::bindings::roomia::plugin::{
    host, net, room_status, secrets, settings, storage, timer, types,
};
use crate::frames::{
    API_VERSION, Activity, Capability, HostError, Import, ImportValue, Level, Limit, Load, Log,
    MAX_LOG_MESSAGE_BYTES, MAX_LOGS_PER_CALL, MAX_NET_HEAD_BYTES, MAX_NET_REQUEST_BODY_BYTES,
    MAX_STORAGE_KEY_BYTES, MAX_STORAGE_VALUE_BYTES, MAX_STRING_BYTES, NetRequest, Value,
};
use crate::limits::Resources;
use crate::{check_string, truncate_string};

type BrokerReply = (Result<ImportValue, HostError>, Duration);
pub(crate) type Broker = Box<dyn FnMut(Import) -> io::Result<BrokerReply>>;

/// A capability call's reply: a value or an error the plugin handles itself.
/// The outer error is a trap.
type Reply<T> = wasmtime::Result<Result<T, types::Error>>;

pub(crate) struct Host {
    pub resources: Resources,
    pub deadline: Instant,
    plugin_id: String,
    granted: BTreeSet<Capability>,
    settings: BTreeMap<String, Value>,
    broker: Option<Broker>,
    logs: Vec<Log>,
    log_times: VecDeque<Instant>,
    denied: BTreeMap<Capability, u64>,
    next_timer_id: u32,
}

impl Host {
    pub fn new(load: Load, memory_bytes: usize, broker: Option<Broker>) -> Self {
        Self {
            resources: Resources { memory_bytes },
            deadline: Instant::now(),
            plugin_id: load.plugin_id,
            granted: load.granted,
            settings: load.settings,
            broker,
            logs: Vec::new(),
            log_times: VecDeque::new(),
            denied: BTreeMap::new(),
            next_timer_id: 1,
        }
    }

    pub fn check_deadline(&self) -> Result<(), HostError> {
        if Instant::now() >= self.deadline {
            return Err(HostError::Limit(Limit::Deadline));
        }
        Ok(())
    }

    pub fn take_activity(&mut self) -> Activity {
        Activity {
            logs: std::mem::take(&mut self.logs),
            denied: std::mem::take(&mut self.denied),
        }
    }

    fn import(&mut self, call: Import) -> wasmtime::Result<Result<ImportValue, HostError>> {
        self.check_deadline()?;
        if let Some(broker) = &mut self.broker {
            let started = Instant::now();
            let (result, wait) = broker(call)?;
            // Only the broker's ask and fetch time is exempt. The round trip
            // bounds that measurement, never granting extra execution time.
            if wait > started.elapsed() {
                return Err(HostError::Invalid("invalid broker wait duration".into()).into());
            }
            self.deadline = self
                .deadline
                .checked_add(wait)
                .ok_or(HostError::Limit(Limit::Deadline))?;
            self.check_deadline()?;
            return Ok(result);
        }
        let capability = call.capability();
        if !self.granted.contains(&capability) {
            let count = self.denied.entry(capability).or_default();
            *count = count.saturating_add(1);
            return Ok(Err(HostError::Denied(capability)));
        }
        Ok(match call {
            Import::SettingsGet(key) => Ok(ImportValue::Setting(self.settings.get(&key).cloned())),
            Import::SettingsKeys => Ok(ImportValue::Keys(self.settings.keys().cloned().collect())),
            // Without a broker nothing keeps timers or sends their events.
            Import::TimerSet { .. } | Import::TimerClear(_) => Ok(ImportValue::Unit),
            _ => Err(HostError::Unavailable(capability)),
        })
    }

    /// Denied, revoked and other capability errors go back to the plugin.
    /// Deadline and protocol faults trap.
    fn call<T>(&mut self, call: Import, lift: impl FnOnce(ImportValue) -> Option<T>) -> Reply<T> {
        match self.import(call)? {
            Ok(value) => lift(value).map(Ok).ok_or_else(unexpected_reply),
            Err(error) => Ok(Err(capability_error(error)?)),
        }
    }
}

impl host::Host for Host {
    fn api_version(&mut self) -> wasmtime::Result<String> {
        self.check_deadline()?;
        Ok(API_VERSION.into())
    }

    fn plugin_id(&mut self) -> wasmtime::Result<String> {
        self.check_deadline()?;
        Ok(self.plugin_id.clone())
    }

    fn log(&mut self, level: host::Level, mut message: String) -> wasmtime::Result<()> {
        self.check_deadline()?;
        check_string(&message)?;
        let now = Instant::now();
        while self
            .log_times
            .front()
            .is_some_and(|at| now.duration_since(*at) >= Duration::from_secs(1))
        {
            self.log_times.pop_front();
        }
        if self.log_times.len() < 20 && self.logs.len() < MAX_LOGS_PER_CALL {
            self.log_times.push_back(now);
            truncate_string(&mut message, MAX_LOG_MESSAGE_BYTES);
            let level = match level {
                host::Level::Debug => Level::Debug,
                host::Level::Info => Level::Info,
                host::Level::Warn => Level::Warn,
                host::Level::Error => Level::Error,
            };
            self.logs.push(Log { level, message });
        }
        Ok(())
    }

    fn now_ms(&mut self) -> wasmtime::Result<u64> {
        self.check_deadline()?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
        Ok(now.as_millis().try_into()?)
    }

    fn random(&mut self, len: u32) -> wasmtime::Result<Vec<u8>> {
        self.check_deadline()?;
        if len > 256 {
            return Err(HostError::Invalid("random exceeds 256 bytes".into()).into());
        }
        let mut bytes = vec![0; len as usize];
        getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("random source: {error}"))?;
        Ok(bytes)
    }
}

impl settings::Host for Host {
    fn get(&mut self, key: String) -> Reply<Option<types::Value>> {
        if let Some(error) = too_long(&key, MAX_STRING_BYTES, "setting key") {
            return Ok(Err(error));
        }
        self.call(Import::SettingsGet(key), |value| match value {
            ImportValue::Setting(value) => Some(value.map(wit_value)),
            _ => None,
        })
    }

    fn keys(&mut self) -> Reply<Vec<String>> {
        self.call(Import::SettingsKeys, keys)
    }
}

impl storage::Host for Host {
    fn get(&mut self, key: String) -> Reply<Option<Vec<u8>>> {
        if let Some(error) = too_long(&key, MAX_STORAGE_KEY_BYTES, "storage key") {
            return Ok(Err(error));
        }
        self.call(Import::StorageGet(key), |value| match value {
            ImportValue::Bytes(bytes) => Some(bytes),
            _ => None,
        })
    }

    fn set(&mut self, key: String, data: Vec<u8>) -> Reply<()> {
        if let Some(error) = too_long(&key, MAX_STORAGE_KEY_BYTES, "storage key") {
            return Ok(Err(error));
        }
        // Keep oversized values off the broker pipe.
        if data.len() > MAX_STORAGE_VALUE_BYTES {
            return Ok(Err(types::Error::Limit(
                "storage value exceeds 1 MiB".into(),
            )));
        }
        self.call(Import::StorageSet(key, data), unit)
    }

    fn delete(&mut self, key: String) -> Reply<()> {
        if let Some(error) = too_long(&key, MAX_STORAGE_KEY_BYTES, "storage key") {
            return Ok(Err(error));
        }
        self.call(Import::StorageDelete(key), unit)
    }

    fn list(&mut self, prefix: String) -> Reply<Vec<String>> {
        if let Some(error) = too_long(&prefix, MAX_STORAGE_KEY_BYTES, "storage prefix") {
            return Ok(Err(error));
        }
        self.call(Import::StorageList(prefix), keys)
    }
}

impl secrets::Host for Host {
    fn get(&mut self, name: String) -> Reply<String> {
        if let Some(error) = too_long(&name, MAX_STRING_BYTES, "secret name") {
            return Ok(Err(error));
        }
        self.call(Import::SecretGet(name), |value| match value {
            ImportValue::Secret(secret) => Some(secret.0),
            _ => None,
        })
    }
}

impl net::Host for Host {
    fn fetch(&mut self, req: net::Request) -> Reply<net::Response> {
        let mut request = NetRequest {
            method: req.method,
            url: req.url,
            headers: req.headers,
            body: req.body,
        };
        let call =
            if request.body.len() > MAX_NET_REQUEST_BODY_BYTES || request.has_oversized_head() {
                // Report the attempted call for broker auditing without sending oversized data.
                truncate_string(&mut request.method, MAX_NET_HEAD_BYTES);
                truncate_string(&mut request.url, MAX_NET_HEAD_BYTES);
                Import::NetFetchOversized {
                    method: request.method,
                    url: request.url,
                    body_bytes: request.body.len() as u64,
                }
            } else {
                Import::NetFetch(request)
            };
        self.call(call, |value| match value {
            ImportValue::NetResponse(response) => Some(net::Response {
                status: response.status,
                headers: response.headers,
                body: response.body,
            }),
            _ => None,
        })
    }
}

impl room_status::Host for Host {
    fn room(&mut self) -> Reply<room_status::RoomInfo> {
        self.call(Import::Room, |value| match value {
            ImportValue::Room(room) => Some(room_status::RoomInfo {
                name: room.name,
                chairs_busy: room.chairs_busy,
                chairs_total: room.chairs_total,
            }),
            _ => None,
        })
    }

    fn jobs(&mut self, limit: u16) -> Reply<Vec<room_status::Job>> {
        self.call(Import::Jobs(limit), |value| match value {
            ImportValue::Jobs(jobs) => Some(
                jobs.into_iter()
                    .map(|job| room_status::Job {
                        id: job.id,
                        agent: job.agent,
                        status: job.status,
                        started_ms: job.started_ms,
                        finished_ms: job.finished_ms,
                    })
                    .collect(),
            ),
            _ => None,
        })
    }

    fn quotas(&mut self) -> Reply<Vec<room_status::Quota>> {
        self.call(Import::Quotas, |value| match value {
            ImportValue::Quotas(quotas) => Some(
                quotas
                    .into_iter()
                    .map(|quota| room_status::Quota {
                        account: quota.account,
                        window: quota.window,
                        used_percent: quota.used_percent,
                    })
                    .collect(),
            ),
            _ => None,
        })
    }
}

impl timer::Host for Host {
    fn set_interval(&mut self, ms: u32) -> Reply<u32> {
        let id = self.next_timer_id;
        let Some(next_id) = id.checked_add(1) else {
            return Ok(Err(types::Error::Limit("timer IDs exhausted".into())));
        };
        // The broker keeps the timer table, applies the 1 s minimum and the
        // limit of 8, and sends the timer events.
        let reply = self.call(Import::TimerSet { id, ms }, unit)?;
        if reply.is_ok() {
            self.next_timer_id = next_id;
        }
        Ok(reply.map(|()| id))
    }

    fn clear(&mut self, id: u32) -> Reply<()> {
        self.call(Import::TimerClear(id), unit)
    }
}

fn unit(value: ImportValue) -> Option<()> {
    matches!(value, ImportValue::Unit).then_some(())
}

fn keys(value: ImportValue) -> Option<Vec<String>> {
    match value {
        ImportValue::Keys(keys) => Some(keys),
        _ => None,
    }
}

fn wit_value(value: Value) -> types::Value {
    match value {
        Value::Str(value) => types::Value::Str(value),
        Value::Int(value) => types::Value::Int(value),
        Value::Float(value) => types::Value::Float(value),
        Value::Boolean(value) => types::Value::Boolean(value),
        Value::List(value) => types::Value::List(value),
    }
}

/// A bad argument the plugin can handle, so not a trap.
fn too_long(value: &str, max: usize, what: &str) -> Option<types::Error> {
    (value.len() > max).then(|| types::Error::Invalid(format!("{what} exceeds {max} bytes")))
}

fn unexpected_reply() -> wasmtime::Error {
    HostError::Invalid("unexpected reply from the broker".into()).into()
}

/// Capability errors become the WIT error. Anything else (an execution
/// limit or a protocol fault) traps.
fn capability_error(error: HostError) -> wasmtime::Result<types::Error> {
    Ok(match error {
        HostError::Denied(_) => types::Error::Denied(error.to_string()),
        HostError::DeniedWithReason(message) => types::Error::Denied(message),
        HostError::Unavailable(_) => types::Error::Unavailable(error.to_string()),
        HostError::Invalid(message) => types::Error::Invalid(message),
        HostError::CapabilityLimit(message) => types::Error::Limit(message),
        HostError::Failed(message) => types::Error::Failed(message),
        error => return Err(error.into()),
    })
}
