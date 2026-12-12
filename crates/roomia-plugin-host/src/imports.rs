use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::io;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::bindings::roomia::plugin::{host, settings, timer};
use crate::frames::{
    API_VERSION, Activity, Capability, HostError, Import, ImportValue, Level, Limit, Load, Log,
    Value,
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
            let result = broker(call)?;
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
            Import::NetFetch => Err(HostError::Unavailable(capability)),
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
