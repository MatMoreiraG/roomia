use std::io;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wasmtime::{Engine, ResourceLimiter, Store};

use crate::frames::{HostError, Limit, Limits};
use crate::imports::Host;

pub(crate) struct ExecutionLimits {
    pub memory_bytes: usize,
    time_budget: Duration,
    fuel: u64,
}

impl ExecutionLimits {
    pub fn new(limits: Limits) -> Result<Self, HostError> {
        let memory_bytes = limits
            .memory_mib
            .checked_mul(1024 * 1024)
            .and_then(|bytes| usize::try_from(bytes).ok())
            .filter(|bytes| *bytes != 0)
            .ok_or_else(|| {
                HostError::Invalid("memory_mib must be a positive representable size".into())
            })?;
        if limits.call_ms == 0 || limits.fuel_per_call == 0 {
            return Err(HostError::Invalid(
                "time and fuel budgets must be positive".into(),
            ));
        }
        let time_budget = Duration::from_millis(limits.call_ms) + Duration::from_millis(10);
        Ok(Self {
            memory_bytes,
            time_budget,
            fuel: limits.fuel_per_call,
        })
    }

    pub fn fuel(&self) -> u64 {
        self.fuel
    }

    pub fn begin(&self, store: &mut Store<Host>) -> Result<(), HostError> {
        let deadline = Instant::now()
            .checked_add(self.time_budget)
            .ok_or_else(|| HostError::Invalid("call_ms is too large".into()))?;
        store.set_fuel(self.fuel).map_err(crate::load_error)?;
        store.data_mut().deadline = deadline;
        store.set_epoch_deadline(1);
        Ok(())
    }
}

pub(crate) struct Resources {
    pub memory_bytes: usize,
}

impl ResourceLimiter for Resources {
    fn memory_growing(
        &mut self,
        _: usize,
        desired: usize,
        _: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if desired > self.memory_bytes {
            return Err(HostError::Limit(Limit::Memory).into());
        }
        Ok(true)
    }

    fn table_growing(
        &mut self,
        _: usize,
        desired: usize,
        _: Option<usize>,
    ) -> wasmtime::Result<bool> {
        if desired > 10_000 {
            return Err(HostError::Limit(Limit::Table).into());
        }
        Ok(true)
    }

    fn instances(&self) -> usize {
        // One component per store. The component's canonical ABI adapters
        // can each instantiate a separate core module.
        32
    }

    fn memories(&self) -> usize {
        1
    }

    fn tables(&self) -> usize {
        4
    }
}

/// Epochs belong to this engine, so the ticker lives in the runtime process.
/// The store's callback checks its monotonic deadline on each tick.
pub(crate) struct EpochTicker {
    stop: Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl EpochTicker {
    pub fn start(engine: Engine) -> io::Result<Self> {
        let (stop, receiver) = mpsc::channel();
        let thread = thread::Builder::new()
            .name("roomia-plugin-epoch".into())
            .spawn(move || tick(engine, receiver))?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for EpochTicker {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn tick(engine: Engine, stop: Receiver<()>) {
    while stop.recv_timeout(Duration::from_millis(1)) == Err(RecvTimeoutError::Timeout) {
        engine.increment_epoch();
    }
}
