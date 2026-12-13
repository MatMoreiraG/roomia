use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::bindings::roomia::plugin::{host, net, room_status, secrets, settings, storage, timer};
use crate::frames::{
    API_VERSION, Activity, Capability, HostError, Import, ImportValue, Level, Limit, Load, Log,
    MAX_NET_HEAD_BYTES, MAX_NET_REQUEST_BODY_BYTES, NetRequest, Value,
};
use crate::limits::Resources;
use crate::{check_string, truncate_string};

pub(crate) type Broker = Box<dyn FnMut(Import) -> io::Result<Result<ImportValue, HostError>>>;

pub(crate) struct Host {
    pub resources: Resources,
    pub deadline: Instant,
    pub timers: BTreeMap<u32, u32>,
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
            timers: BTreeMap::new(),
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
            timers: self.timers.clone(),
        }
    }

    fn import(&mut self, call: Import) -> wasmtime::Result<Result<ImportValue, HostError>> {
        self.check_deadline()?;
        if let Some(broker) = &mut self.broker {
            let wait_started = (call.capability() == Capability::Net).then(Instant::now);
            let result = broker(call)?;
            if let Some(started) = wait_started {
                // The broker applies the network deadline while guest execution is paused.
                self.deadline += started.elapsed();
            }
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
            Import::TimerSetInterval | Import::TimerClear => Ok(ImportValue::Unit),
            _ => Err(HostError::Unavailable(capability)),
        })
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
        if self.log_times.len() < 20 {
            self.log_times.push_back(now);
            truncate_string(&mut message, 4 * 1024);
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

// These WIT signatures have no error variant. A typed trap reports denial to
// the broker without disclosing whether a setting exists.
impl settings::Host for Host {
    fn get(&mut self, key: String) -> wasmtime::Result<Option<settings::Value>> {
        check_string(&key)?;
        let ImportValue::Setting(value) = self.import(Import::SettingsGet(key))?? else {
            return Err(HostError::Invalid("expected a setting from the broker".into()).into());
        };
        Ok(value.map(|value| match value {
            Value::Str(value) => settings::Value::Str(value),
            Value::Int(value) => settings::Value::Int(value),
            Value::Float(value) => settings::Value::Float(value),
            Value::Boolean(value) => settings::Value::Boolean(value),
            Value::List(value) => settings::Value::List(value),
        }))
    }

    fn keys(&mut self) -> wasmtime::Result<Vec<String>> {
        let ImportValue::Keys(keys) = self.import(Import::SettingsKeys)?? else {
            return Err(HostError::Invalid("expected setting keys from the broker".into()).into());
        };
        Ok(keys)
    }
}

impl storage::Host for Host {
    fn get(&mut self, key: String) -> wasmtime::Result<Option<Vec<u8>>> {
        check_string(&key)?;
        match self.import(Import::StorageGet(key))?? {
            ImportValue::Bytes(bytes) => Ok(bytes),
            _ => Err(unexpected_reply()),
        }
    }

    fn set(&mut self, key: String, data: Vec<u8>) -> wasmtime::Result<Result<(), timer::Error>> {
        check_string(&key)?;
        // Keep oversized values off the broker pipe.
        if data.len() > 1024 * 1024 {
            return Ok(Err(timer::Error::Limit(
                "storage value exceeds 1 MiB".into(),
            )));
        }
        unit_result(self.import(Import::StorageSet(key, data))?)
    }

    fn delete(&mut self, key: String) -> wasmtime::Result<Result<(), timer::Error>> {
        check_string(&key)?;
        unit_result(self.import(Import::StorageDelete(key))?)
    }

    fn list(&mut self, prefix: String) -> wasmtime::Result<Vec<String>> {
        check_string(&prefix)?;
        match self.import(Import::StorageList(prefix))?? {
            ImportValue::Keys(keys) => Ok(keys),
            _ => Err(unexpected_reply()),
        }
    }
}

impl secrets::Host for Host {
    fn get(&mut self, name: String) -> wasmtime::Result<Result<String, timer::Error>> {
        check_string(&name)?;
        match self.import(Import::SecretGet(name))? {
            Ok(ImportValue::Secret(secret)) => Ok(Ok(secret.0)),
            Err(error) => Ok(Err(capability_error(error)?)),
            Ok(_) => Err(unexpected_reply()),
        }
    }
}

impl net::Host for Host {
    fn fetch(
        &mut self,
        req: net::Request,
    ) -> wasmtime::Result<Result<net::Response, timer::Error>> {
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
        match self.import(call)? {
            Ok(ImportValue::NetResponse(response)) => Ok(Ok(net::Response {
                status: response.status,
                headers: response.headers,
                body: response.body,
            })),
            Err(error) => Ok(Err(capability_error(error)?)),
            Ok(_) => Err(unexpected_reply()),
        }
    }
}

impl room_status::Host for Host {
    fn room(&mut self) -> wasmtime::Result<room_status::RoomInfo> {
        match self.import(Import::Room)?? {
            ImportValue::Room(room) => Ok(room_status::RoomInfo {
                name: room.name,
                chairs_busy: room.chairs_busy,
                chairs_total: room.chairs_total,
            }),
            _ => Err(unexpected_reply()),
        }
    }

    fn jobs(&mut self, limit: u16) -> wasmtime::Result<Vec<room_status::Job>> {
        match self.import(Import::Jobs(limit))?? {
            ImportValue::Jobs(jobs) => Ok(jobs
                .into_iter()
                .map(|job| room_status::Job {
                    id: job.id,
                    agent: job.agent,
                    status: job.status,
                    started_ms: job.started_ms,
                    finished_ms: job.finished_ms,
                })
                .collect()),
            _ => Err(unexpected_reply()),
        }
    }

    fn quotas(&mut self) -> wasmtime::Result<Vec<room_status::Quota>> {
        match self.import(Import::Quotas)?? {
            ImportValue::Quotas(quotas) => Ok(quotas
                .into_iter()
                .map(|quota| room_status::Quota {
                    account: quota.account,
                    window: quota.window,
                    used_percent: quota.used_percent,
                })
                .collect()),
            _ => Err(unexpected_reply()),
        }
    }
}

fn unexpected_reply() -> wasmtime::Error {
    HostError::Invalid("unexpected reply from the broker".into()).into()
}

fn unit_result(
    result: Result<ImportValue, HostError>,
) -> wasmtime::Result<Result<(), timer::Error>> {
    match result {
        Ok(ImportValue::Unit) => Ok(Ok(())),
        Err(error) => Ok(Err(capability_error(error)?)),
        Ok(_) => Err(unexpected_reply()),
    }
}

fn capability_error(error: HostError) -> wasmtime::Result<timer::Error> {
    Ok(match error {
        HostError::Denied(_) => timer::Error::Denied(error.to_string()),
        HostError::DeniedWithReason(message) => timer::Error::Denied(message),
        HostError::Unavailable(_) => timer::Error::Unavailable(error.to_string()),
        HostError::Invalid(message) => timer::Error::Invalid(message),
        HostError::CapabilityLimit(message) => timer::Error::Limit(message),
        HostError::Failed(message) => timer::Error::Failed(message),
        error => return Err(error.into()),
    })
}

impl timer::Host for Host {
    fn set_interval(&mut self, ms: u32) -> wasmtime::Result<Result<u32, timer::Error>> {
        match self.import(Import::TimerSetInterval)? {
            Ok(ImportValue::Unit) => {}
            Err(HostError::Denied(Capability::Timer)) => {
                return Ok(Err(timer::Error::Denied("timer capability denied".into())));
            }
            Err(error) => return Err(error.into()),
            Ok(_) => {
                return Err(
                    HostError::Invalid("expected a timer permit from the broker".into()).into(),
                );
            }
        }
        if ms < 1_000 {
            return Ok(Err(timer::Error::Invalid(
                "minimum timer interval is 1000 ms".into(),
            )));
        }
        if self.timers.len() >= 8 {
            return Ok(Err(timer::Error::Limit("at most 8 active timers".into())));
        }
        let id = self.next_timer_id;
        let Some(next_id) = id.checked_add(1) else {
            return Ok(Err(timer::Error::Limit("timer IDs exhausted".into())));
        };
        self.next_timer_id = next_id;
        self.timers.insert(id, ms);
        Ok(Ok(id))
    }

    fn clear(&mut self, id: u32) -> wasmtime::Result<()> {
        if self.import(Import::TimerClear)?? != ImportValue::Unit {
            return Err(
                HostError::Invalid("expected a timer permit from the broker".into()).into(),
            );
        }
        self.timers.remove(&id);
        Ok(())
    }
}
