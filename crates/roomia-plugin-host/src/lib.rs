pub mod frames;
use std::{
    fs::File,
    io::{self, Read},
    path::Path,
};

#[cfg(feature = "runtime")]
mod imports;
#[cfg(feature = "runtime")]
mod limits;

#[cfg(feature = "runtime")]
use std::cell::RefCell;
#[cfg(feature = "runtime")]
use std::collections::BTreeSet;
#[cfg(feature = "runtime")]
use std::io::Write;
#[cfg(feature = "runtime")]
use std::rc::Rc;

#[cfg(feature = "runtime")]
use frames::{
    Activity, Call, CallReply, Capability, Event, HostError, Load, LoadFailure, MAX_STRING_BYTES,
    Request, Response,
};
#[cfg(feature = "runtime")]
use imports::{Broker, Host};
#[cfg(feature = "runtime")]
use limits::{EpochTicker, ExecutionLimits};
#[cfg(feature = "runtime")]
use wasmparser::{
    ComponentTypeRef, Encoding, Parser, Payload, Validator, component_types::ComponentEntityType,
};
#[cfg(feature = "runtime")]
use wasmtime::component::{Component, HasSelf, Linker};
#[cfg(feature = "runtime")]
use wasmtime::{Config, Engine, Store, Trap, UpdateDeadline};

#[cfg(feature = "runtime")]
mod bindings {
    wasmtime::component::bindgen!({
        path: "../../wit/roomia-plugin",
        inline: "
            package roomia:plugin-host;
            world runtime {
                include roomia:plugin/plugin@0.1.0;
                import roomia:plugin/storage@0.1.0;
                import roomia:plugin/secrets@0.1.0;
                import roomia:plugin/room-status@0.1.0;
                import roomia:plugin/net@0.1.0;
            }
        ",
        world: "roomia:plugin-host/runtime",
        imports: { default: trappable },
    });
}

#[cfg(feature = "runtime")]
use bindings::exports::roomia::plugin::guest;
#[cfg(feature = "runtime")]
use bindings::roomia::plugin::{host, net, room_status, secrets, settings, storage, timer};

#[cfg(feature = "runtime")]
const HOST_INTERFACE: &str = "roomia:plugin/host@0.1.0";
#[cfg(feature = "runtime")]
const SETTINGS_INTERFACE: &str = "roomia:plugin/settings@0.1.0";
#[cfg(feature = "runtime")]
const TIMER_INTERFACE: &str = "roomia:plugin/timer@0.1.0";
#[cfg(feature = "runtime")]
const STORAGE_INTERFACE: &str = "roomia:plugin/storage@0.1.0";
#[cfg(feature = "runtime")]
const SECRETS_INTERFACE: &str = "roomia:plugin/secrets@0.1.0";
#[cfg(feature = "runtime")]
const ROOM_STATUS_INTERFACE: &str = "roomia:plugin/room-status@0.1.0";
#[cfg(feature = "runtime")]
const NET_INTERFACE: &str = "roomia:plugin/net@0.1.0";
#[cfg(feature = "runtime")]
const TYPES_INTERFACE: &str = "roomia:plugin/types@0.1.0";
/// The guard after the linear memory (and, by Wasmtime's default, before it).
/// Set explicitly with `memory_reservation` so the address space the engine
/// reserves per memory is known for `RLIMIT_AS`: guard + reservation + guard.
/// 64 KiB is a first value; the final size is still to be measured.
#[cfg(feature = "runtime")]
const MEMORY_GUARD_BYTES: u64 = 64 * 1024;

/// Allow at most 8 MiB of binary input before parsing or compiling a component.
const MAX_COMPONENT_BYTES: u64 = 8 * 1024 * 1024;

/// Read a component within the same size limit used by the installer and runtime.
pub fn read_component(path: &Path) -> io::Result<Vec<u8>> {
    let metadata = std::fs::metadata(path)?;
    if !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a regular component file",
        ));
    }
    let too_large = || io::Error::new(io::ErrorKind::InvalidData, "component exceeds 8 MiB");
    if metadata.len() > MAX_COMPONENT_BYTES {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    File::open(path)?
        .take(MAX_COMPONENT_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_COMPONENT_BYTES {
        return Err(too_large());
    }
    Ok(bytes)
}

#[cfg(feature = "runtime")]
pub struct Runtime {
    plugin: bindings::Runtime,
    store: Store<Host>,
    limits: ExecutionLimits,
    state: State,
    _ticker: EpochTicker,
}

#[derive(PartialEq, Eq)]
#[cfg(feature = "runtime")]
enum State {
    Loaded,
    Running,
    Stopped,
}

#[cfg(feature = "runtime")]
impl Runtime {
    /// Load a binary component using the manifest declarations and grants
    /// supplied by the broker.
    pub fn load(load: Load) -> Result<(Self, Activity), LoadFailure> {
        Self::load_with_broker(load, None)
    }

    fn load_with_broker(
        load: Load,
        broker: Option<Broker>,
    ) -> Result<(Self, Activity), LoadFailure> {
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
        let bytes = read_component(&load.component_path).map_err(|error| {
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
            .memory_guard_size(MEMORY_GUARD_BYTES)
            .memory_reservation_for_growth(0);
        let engine = Engine::new(&config).map_err(load_error)?;
        let component = Component::new(&engine, &bytes).map_err(load_error)?;

        let mut linker = Linker::new(&engine);
        host::add_to_linker::<_, HasSelf<Host>>(&mut linker, |host| host).map_err(load_error)?;
        // The shared types have no functions, so linking them grants nothing.
        linker.instance(TYPES_INTERFACE).map_err(load_error)?;
        if load.declared.contains(&Capability::Settings) {
            settings::add_to_linker::<_, HasSelf<Host>>(&mut linker, |host| host)
                .map_err(load_error)?;
        }
        if load.declared.contains(&Capability::Timer) {
            timer::add_to_linker::<_, HasSelf<Host>>(&mut linker, |host| host)
                .map_err(load_error)?;
        }
        if load.declared.contains(&Capability::Storage) {
            storage::add_to_linker::<_, HasSelf<Host>>(&mut linker, |host| host)
                .map_err(load_error)?;
        }
        if load.declared.contains(&Capability::Secrets) {
            secrets::add_to_linker::<_, HasSelf<Host>>(&mut linker, |host| host)
                .map_err(load_error)?;
        }
        if load.declared.contains(&Capability::RoomStatus) {
            room_status::add_to_linker::<_, HasSelf<Host>>(&mut linker, |host| host)
                .map_err(load_error)?;
        }
        if load.declared.contains(&Capability::Net) {
            net::add_to_linker::<_, HasSelf<Host>>(&mut linker, |host| host).map_err(load_error)?;
        }
        let pre = linker.instantiate_pre(&component).map_err(load_error)?;
        let pre = bindings::RuntimePre::new(pre).map_err(load_error)?;

        let mut store = Store::new(&engine, Host::new(load, limits.memory_bytes, broker));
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
        let activity = store.data_mut().take_activity();
        let plugin = match result {
            Ok(plugin) => plugin,
            Err(error) => return Err(LoadFailure { error, activity }),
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
        result
    }
}

/// Serve one plugin session. Standard output is reserved for protocol frames.
#[cfg(feature = "runtime")]
pub fn serve(mut input: impl Read + 'static, mut output: impl Write + 'static) -> io::Result<()> {
    use frames::{read_frame, write_frame};

    let (load, brokered) = match read_frame(&mut input)? {
        Some(Request::Load(load)) => (load, false),
        Some(Request::BrokeredLoad(load)) => (load, true),
        Some(_) => {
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
    #[cfg(target_os = "linux")]
    limit_address_space(load.limits.memory_mib)?;
    let pipes = Rc::new(RefCell::new((input, output)));
    let broker = brokered.then(|| {
        let pipes = Rc::clone(&pipes);
        Box::new(move |call| {
            let (input, output) = &mut *pipes.borrow_mut();
            write_frame(output, &Response::Import(call))?;
            match frames::read_frame_with_wait(input)? {
                Some((Request::ImportResult(result), wait)) => Ok((result, wait)),
                _ => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "expected broker import result",
                )),
            }
        }) as Broker
    });
    let (mut runtime, activity) = match Runtime::load_with_broker(load, broker) {
        Ok(loaded) => loaded,
        Err(error) => return write_frame(&mut pipes.borrow_mut().1, &Response::Loaded(Err(error))),
    };
    write_frame(&mut pipes.borrow_mut().1, &Response::Loaded(Ok(activity)))?;
    loop {
        // Drop the pipe borrow before invoking the guest, which can call back to the broker.
        let request = read_frame(&mut pipes.borrow_mut().0)?;
        let Some(request) = request else {
            return Ok(());
        };
        let reply = match request {
            Request::Call(call) => runtime.call(call),
            _ => CallReply {
                result: Err(HostError::Invalid("expected a guest call".into())),
                activity: runtime.store.data_mut().take_activity(),
            },
        };
        write_frame(&mut pipes.borrow_mut().1, &Response::Called(reply))?;
    }
}

/// Cap this process's virtual address space at the engine's linear memory
/// reservation (`memory_mib`, plus its guard regions) and the runtime's own
/// needs. Only the plugin host process calls `serve`, so the limit never
/// reaches the app or CLI. Measured with `VmPeak` while loading and calling the
/// test components: the runtime needs about 170 MiB beyond the reservation, so
/// the design's 256 MiB headroom covers it.
#[cfg(all(feature = "runtime", target_os = "linux"))]
fn limit_address_space(memory_mib: u64) -> io::Result<()> {
    const RUNTIME_HEADROOM: u64 = 256 * 1024 * 1024;
    let limit = memory_mib
        .checked_mul(1024 * 1024)
        .and_then(|bytes| bytes.checked_add(RUNTIME_HEADROOM))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "memory_mib is too large"))?;
    // SAFETY: getrlimit and setrlimit only inspect and change this process's
    // own resource limits. The new soft limit never exceeds the hard limit.
    unsafe {
        let mut current = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_AS, &mut current) != 0 {
            return Err(io::Error::last_os_error());
        }
        let soft = if current.rlim_max == libc::RLIM_INFINITY {
            limit
        } else {
            limit.min(current.rlim_max)
        };
        let new = libc::rlimit {
            rlim_cur: soft,
            rlim_max: current.rlim_max,
        };
        if libc::setrlimit(libc::RLIMIT_AS, &new) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(feature = "runtime")]
fn check_imports(bytes: &[u8], declared: &BTreeSet<Capability>) -> Result<(), HostError> {
    let parse_error = |error: wasmparser::BinaryReaderError| load_error(error.into());
    let mut types_imports = Vec::new();
    let mut depth = 0;
    for payload in Parser::new(0).parse_all(bytes) {
        match payload.map_err(parse_error)? {
            Payload::Version { encoding, .. } => {
                if depth == 0 && encoding != Encoding::Component {
                    return Err(HostError::Load("expected a WebAssembly component".into()));
                }
                depth += 1;
            }
            Payload::End(_) => depth -= 1,
            Payload::StartSection { .. } | Payload::ComponentStartSection { .. } => {
                return Err(HostError::Load(
                    "WebAssembly start sections are not allowed".into(),
                ));
            }
            // Nested imports can only be wired up from within the component.
            Payload::ComponentImportSection(imports) if depth == 1 => {
                for import in imports {
                    let import = import.map_err(parse_error)?;
                    let name = import.name.full_name();
                    let allowed = match name.as_ref() {
                        HOST_INTERFACE => true,
                        TYPES_INTERFACE => {
                            types_imports.push(import.name.name);
                            true
                        }
                        SETTINGS_INTERFACE => declared.contains(&Capability::Settings),
                        TIMER_INTERFACE => declared.contains(&Capability::Timer),
                        STORAGE_INTERFACE => declared.contains(&Capability::Storage),
                        SECRETS_INTERFACE => declared.contains(&Capability::Secrets),
                        ROOM_STATUS_INTERFACE => declared.contains(&Capability::RoomStatus),
                        NET_INTERFACE => declared.contains(&Capability::Net),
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
    let types = Validator::new().validate_all(bytes).map_err(parse_error)?;
    // Every capability uses the shared WIT types. This interface exports only types.
    for name in types_imports {
        if !matches!(
            types.component_item_for_import(name).map(|item| item.ty),
            Some(ComponentEntityType::Instance(instance))
                if types[instance].exports.values().all(|item| matches!(item.ty, ComponentEntityType::Type { .. }))
        ) {
            return Err(HostError::UndeclaredImport(TYPES_INTERFACE.into()));
        }
    }
    Ok(())
}

#[cfg(feature = "runtime")]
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

#[cfg(feature = "runtime")]
fn check_string(value: &str) -> Result<(), HostError> {
    if value.len() > MAX_STRING_BYTES {
        return Err(HostError::Invalid("string exceeds 64 KiB".into()));
    }
    Ok(())
}

#[cfg(feature = "runtime")]
fn truncate_string(value: &mut String, max_bytes: usize) {
    let mut end = max_bytes.min(value.len());
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    value.truncate(end);
}

#[cfg(feature = "runtime")]
fn load_error(error: anyhow::Error) -> HostError {
    let mut message = format!("{error:#}");
    truncate_string(&mut message, MAX_STRING_BYTES);
    HostError::Load(message)
}

#[cfg(feature = "runtime")]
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
