pub mod frames;
mod imports;
mod limits;

use std::collections::BTreeSet;
use std::fmt;
use std::io::{self, Read, Write};

use frames::{
    Activity, Call, CallReply, Capability, Event, HostError, Load, LoadFailure, Request, Response,
};
use imports::Host;
use limits::{EpochTicker, ExecutionLimits};
use wasmparser::{ComponentTypeRef, Encoding, Parser, Payload};
use wasmtime::component::{Component, HasSelf, Linker};
use wasmtime::{Config, Engine, Store, Trap, UpdateDeadline};

mod bindings {
    wasmtime::component::bindgen!({
        path: "../../wit/roomia-plugin",
        world: "plugin",
        imports: { default: trappable },
    });
}

use bindings::exports::roomia::plugin::guest;
use bindings::roomia::plugin::{host, settings, timer};

const HOST_INTERFACE: &str = "roomia:plugin/host@0.1.0";
const SETTINGS_INTERFACE: &str = "roomia:plugin/settings@0.1.0";
const TIMER_INTERFACE: &str = "roomia:plugin/timer@0.1.0";
const MAX_STRING_BYTES: usize = 64 * 1024;

pub struct Runtime {
    plugin: bindings::Plugin,
    store: Store<Host>,
    limits: ExecutionLimits,
    state: State,
    _ticker: EpochTicker,
}

#[derive(PartialEq, Eq)]
enum State {
    Loaded,
    Running,
    Stopped,
}

impl Runtime {
    /// Load a binary component using the manifest declarations and grants
    /// supplied by the broker.
    pub fn load(load: Load) -> Result<(Self, Activity), LoadFailure> {
        if !matches!(load.api.as_str(), "0.1" | frames::API_VERSION) {
            return Err(HostError::UnsupportedApi(load.api).into());
        }
        if !load.granted.is_subset(&load.declared) {
            return Err(HostError::Invalid("grant for undeclared capability".into()).into());
        }
        check_string(&load.plugin_id)?;
        for (key, value) in &load.settings {
            check_string(key)?;
            match value {
                frames::Value::Str(value) => check_string(value)?,
                frames::Value::List(values) => {
                    for value in values {
                        check_string(value)?;
                    }
                }
                _ => {}
            }
        }

        let limits = ExecutionLimits::new(load.limits)?;
        let bytes = std::fs::read(&load.component_path).map_err(|error| {
            HostError::Load(format!(
                "reading {}: {error}",
                load.component_path.display()
            ))
        })?;
        check_imports(&bytes, &load.declared)?;

        // The build omits Wasmtime's threads, GC, cache, and async features.
        let mut config = Config::new();
        config
            .wasm_component_model(true)
            .consume_fuel(true)
            .epoch_interruption(true)
            .max_wasm_stack(512 * 1024)
            .memory_reservation(limits.memory_bytes as u64)
            .memory_reservation_for_growth(0);
        let engine = Engine::new(&config).map_err(load_error)?;
        let component = Component::new(&engine, &bytes).map_err(load_error)?;

        let mut linker = Linker::new(&engine);
        host::add_to_linker::<_, HasSelf<Host>>(&mut linker, |host| host).map_err(load_error)?;
        if load.declared.contains(&Capability::Settings) {
            settings::add_to_linker::<_, HasSelf<Host>>(&mut linker, |host| host)
                .map_err(load_error)?;
        }
        if load.declared.contains(&Capability::Timer) {
            timer::add_to_linker::<_, HasSelf<Host>>(&mut linker, |host| host)
                .map_err(load_error)?;
        }
        let pre = linker.instantiate_pre(&component).map_err(load_error)?;
        let pre = bindings::PluginPre::new(pre).map_err(load_error)?;

        let mut store = Store::new(&engine, Host::new(load, limits.memory_bytes));
        store.limiter(|host| &mut host.resources);
        store.epoch_deadline_callback(|store| {
            store.data().check_deadline()?;
            Ok(UpdateDeadline::Continue(1))
        });
        let ticker =
            EpochTicker::start(engine).map_err(|error| HostError::Load(error.to_string()))?;
        limits.begin(&mut store)?;
        let result = pre
            .instantiate(&mut store)
            .map_err(|error| execution_error(&error).unwrap_or_else(|| load_error(error)))
            .and_then(|plugin| {
                store.data().check_deadline()?;
                Ok(plugin)
            });
        let mut activity = store.data_mut().take_activity();
        let plugin = match result {
            Ok(plugin) => plugin,
            Err(error) => {
                activity.timers.clear();
                return Err(LoadFailure { error, activity });
            }
        };
        Ok((
            Self {
                plugin,
                store,
                limits,
                state: State::Loaded,
                _ticker: ticker,
            },
            activity,
        ))
    }

    pub fn call(&mut self, call: Call) -> CallReply {
        let result = self.invoke(call);
        CallReply {
            result,
            activity: self.store.data_mut().take_activity(),
        }
    }

    fn invoke(&mut self, call: Call) -> Result<(), HostError> {
        if !matches!(
            (&self.state, &call),
            (State::Loaded, Call::Init) | (State::Running, Call::OnEvent(_) | Call::Shutdown)
        ) {
            return Err(HostError::Invalid(
                "expected init, then events, then shutdown".into(),
            ));
        }
        let is_event = matches!(call, Call::OnEvent(_));
        self.limits.begin(&mut self.store)?;
        let guest = self.plugin.roomia_plugin_guest();
        let result = match call {
            Call::Init => guest.call_init(&mut self.store),
            Call::OnEvent(event) => guest.call_on_event(&mut self.store, &guest_event(event)?),
            Call::Shutdown => guest.call_shutdown(&mut self.store).map(Ok),
        };
        let result = match result {
            Ok(result) => self.store.data().check_deadline().and_then(|()| {
                result.map_err(|mut message| {
                    truncate_string(&mut message, MAX_STRING_BYTES);
                    HostError::Guest(message)
                })
            }),
            Err(error) => Err(execution_error(&error).unwrap_or_else(|| {
                let mut message = error.to_string();
                truncate_string(&mut message, MAX_STRING_BYTES);
                HostError::Trap(message)
            })),
        };
        self.state = match (&result, is_event) {
            (Ok(()), _) if self.state == State::Loaded => State::Running,
            (Err(HostError::Guest(_)) | Ok(()), true) => State::Running,
            _ => State::Stopped,
        };
        if self.state == State::Stopped {
            self.store.data_mut().timers.clear();
        }
        result
    }
}

/// Serve one plugin session. Standard output is reserved for protocol frames.
pub fn serve(mut input: impl Read, mut output: impl Write) -> io::Result<()> {
    use frames::{read_frame, write_frame};

    let load = match read_frame(&mut input)? {
        Some(Request::Load(load)) => load,
        Some(Request::Call(_)) => {
            return write_frame(
                &mut output,
                &Response::Loaded(Err(HostError::Invalid(
                    "first frame must load a component".into(),
                )
                .into())),
            );
        }
        None => return Ok(()),
    };
    let (mut runtime, activity) = match Runtime::load(load) {
        Ok(loaded) => loaded,
        Err(error) => return write_frame(&mut output, &Response::Loaded(Err(error))),
    };
    write_frame(&mut output, &Response::Loaded(Ok(activity)))?;
    while let Some(request) = read_frame(&mut input)? {
        let reply = match request {
            Request::Call(call) => runtime.call(call),
            Request::Load(_) => CallReply {
                result: Err(HostError::Invalid("component already loaded".into())),
                activity: runtime.store.data_mut().take_activity(),
            },
        };
        write_frame(&mut output, &Response::Called(reply))?;
    }
    Ok(())
}

fn check_imports(bytes: &[u8], declared: &BTreeSet<Capability>) -> Result<(), HostError> {
    let mut depth = 0;
    for payload in Parser::new(0).parse_all(bytes) {
        match payload.map_err(|error| HostError::Load(error.to_string()))? {
            Payload::Version { encoding, .. } => {
                if depth == 0 && encoding != Encoding::Component {
                    return Err(HostError::Load("expected a WebAssembly component".into()));
                }
                depth += 1;
            }
            Payload::End(_) => depth -= 1,
            // Nested imports can only be wired up from within the component.
            Payload::ComponentImportSection(imports) if depth == 1 => {
                for import in imports {
                    let import = import.map_err(|error| HostError::Load(error.to_string()))?;
                    let name = import.name.full_name();
                    let allowed = match name.as_ref() {
                        HOST_INTERFACE => true,
                        SETTINGS_INTERFACE => declared.contains(&Capability::Settings),
                        TIMER_INTERFACE => declared.contains(&Capability::Timer),
                        _ => false,
                    };
                    if !allowed || !matches!(import.ty, ComponentTypeRef::Instance(_)) {
                        let mut name = name.into_owned();
                        truncate_string(&mut name, MAX_STRING_BYTES);
                        return Err(HostError::UndeclaredImport(name));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn guest_event(event: Event) -> Result<guest::Event, HostError> {
    Ok(match event {
        Event::Timer(id) => guest::Event::Timer(id),
        Event::RoomChanged => guest::Event::RoomChanged,
        Event::SettingsChanged => guest::Event::SettingsChanged,
        Event::Granted(name) => {
            check_string(&name)?;
            guest::Event::Granted(name)
        }
        Event::Revoked(name) => {
            check_string(&name)?;
            guest::Event::Revoked(name)
        }
    })
}

fn check_string(value: &str) -> Result<(), HostError> {
    if value.len() > MAX_STRING_BYTES {
        return Err(HostError::Invalid("string exceeds 64 KiB".into()));
    }
    Ok(())
}

fn truncate_string(value: &mut String, max_bytes: usize) {
    let mut end = max_bytes.min(value.len());
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
}

fn load_error(error: anyhow::Error) -> HostError {
    let mut message = format!("{error:#}");
    truncate_string(&mut message, MAX_STRING_BYTES);
    HostError::Load(message)
}

fn execution_error(error: &anyhow::Error) -> Option<HostError> {
    use frames::Limit;

    if let Some(error) = error.downcast_ref::<HostError>() {
        return Some(error.clone());
    }
    let limit = match error.downcast_ref::<Trap>()? {
        Trap::OutOfFuel => Limit::Fuel,
        Trap::Interrupt => Limit::Deadline,
        Trap::StackOverflow => Limit::CallDepth,
        _ => return None,
    };
    Some(HostError::Limit(limit))
}

impl fmt::Display for HostError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UndeclaredImport(name) => {
                write!(formatter, "undeclared component import {name:?}")
            }
            Self::UnsupportedApi(api) => write!(
                formatter,
                "unsupported plugin API {api:?}, supported API is {}",
                frames::API_VERSION
            ),
            Self::Denied(capability) => write!(formatter, "{capability:?} capability denied"),
            Self::Limit(limit) => write!(formatter, "{limit:?} limit exceeded"),
            Self::Invalid(message)
            | Self::Guest(message)
            | Self::Trap(message)
            | Self::Load(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for HostError {}
