use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use roomia_plugin_host::Runtime;
use roomia_plugin_host::frames::{
    API_VERSION, Call, Capability, Event, HostError, Limit, Limits, Load, MAX_FRAME_BYTES, Request,
    Response, Value, read_frame, write_frame,
};

const COMPONENT: &str = r#"
    (component
        {imports}
        (core module $guest
            {core_imports}
            (memory (export "memory") {pages})
            (func (export "realloc") (param i32 i32 i32 i32) (result i32)
                i32.const 1024)
            (data (i32.const 0) "\00\00\00\00\00\00\00\00\00\00\00\00")
            {extra}
            (func (export "init") (result i32)
                {init}
                i32.const 0)
            (func (export "on-event") (param i32 i32 i32) (result i32)
                i32.const 0)
            (func (export "shutdown"))
        )
        (core instance $guest-instance (instantiate $guest {instance_args}))
        (alias core export $guest-instance "memory" (core memory $memory))
        (alias core export $guest-instance "realloc" (core func $realloc))
        (type $result (result (error string)))
        (type $event (variant
            (case "timer" u32) (case "room-changed") (case "settings-changed")
            (case "granted" string) (case "revoked" string)))
        (func $init (result $result)
            (canon lift (core func $guest-instance "init") (memory $memory)))
        (func $on-event (param "e" $event) (result $result)
            (canon lift (core func $guest-instance "on-event") (memory $memory) (realloc $realloc)))
        (func $shutdown (canon lift (core func $guest-instance "shutdown")))
        (instance $exports
            (export "event" (type $event))
            (export "init" (func $init))
            (export "on-event" (func $on-event))
            (export "shutdown" (func $shutdown)))
        (export "roomia:plugin/guest@0.1.0" (instance $exports))
    )
"#;

fn component(imports: &str, extra: &str, init: &str) -> String {
    COMPONENT
        .replace("{imports}", imports)
        .replace("{core_imports}", "")
        .replace("{instance_args}", "")
        .replace("{pages}", "1")
        .replace("{extra}", extra)
        .replace("{init}", init)
}

fn write_component(path: &Path, wat: &str) {
    std::fs::write(path, wat::parse_str(wat).unwrap()).unwrap();
}

fn load_request(component_path: PathBuf) -> Load {
    Load {
        component_path,
        plugin_id: "test".into(),
        api: API_VERSION.into(),
        limits: Limits {
            memory_mib: 1,
            call_ms: 1_000,
            fuel_per_call: 1_000_000,
        },
        declared: BTreeSet::new(),
        granted: BTreeSet::new(),
        settings: BTreeMap::new(),
    }
}

fn init_result(wat: &str, configure: impl FnOnce(&mut Load)) -> Result<(), HostError> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin.wasm");
    write_component(&path, wat);
    let mut load = load_request(path);
    configure(&mut load);
    let (mut runtime, _) = Runtime::load(load).map_err(|failure| failure.error)?;
    runtime.call(Call::Init).result
}

#[test]
fn infinite_loop_runs_out_of_fuel() {
    let wat = component("", "", "(loop $again (br $again))");
    assert_eq!(
        init_result(&wat, |load| load.limits.fuel_per_call = 10_000),
        Err(HostError::Limit(Limit::Fuel))
    );
}

#[test]
fn component_start_is_subject_to_fuel() {
    let wat = component(
        "",
        "(func $start (loop $again (br $again))) (start $start)",
        "",
    );
    assert_eq!(
        init_result(&wat, |load| load.limits.fuel_per_call = 10_000),
        Err(HostError::Limit(Limit::Fuel))
    );
}

#[test]
fn infinite_loop_hits_epoch_deadline() {
    let wat = component("", "", "(loop $again (br $again))");
    assert_eq!(
        init_result(&wat, |load| {
            load.limits.call_ms = 100;
            load.limits.fuel_per_call = 100_000_000_000;
        }),
        Err(HostError::Limit(Limit::Deadline))
    );
}

#[test]
fn unbounded_allocation_hits_linear_memory_limit() {
    let wat = component(
        "",
        "",
        "(loop $again (drop (memory.grow (i32.const 1))) (br $again))",
    );
    assert_eq!(
        init_result(&wat, |_| {}),
        Err(HostError::Limit(Limit::Memory))
    );
}

#[test]
fn oversized_initial_memory_hits_linear_memory_limit() {
    let wat = component("", "", "").replace(
        "(memory (export \"memory\") 1)",
        "(memory (export \"memory\") 17)",
    );
    assert_eq!(
        init_result(&wat, |_| {}),
        Err(HostError::Limit(Limit::Memory))
    );
}

#[test]
fn recursion_hits_call_depth_limit() {
    let wat = component("", "(func $recurse (call $recurse))", "(call $recurse)");
    assert_eq!(
        init_result(&wat, |_| {}),
        Err(HostError::Limit(Limit::CallDepth))
    );
}

#[test]
fn undeclared_and_inexact_imports_are_refused_before_start() {
    for name in [
        "roomia:plugin/settings@0.1.0",
        "roomia:plugin/host@0.1.1",
        "roomia:plugin/net@0.1.0",
        "wasi:cli/environment@0.2.0",
    ] {
        let import = format!("(import \"{name}\" (instance))");
        let wat = component(&import, "(func $start unreachable) (start $start)", "");
        assert_eq!(
            init_result(&wat, |_| {}),
            Err(HostError::UndeclaredImport(name.into()))
        );
    }
}

#[test]
fn declared_timer_without_grant_is_linked_and_denied() {
    let wat = COMPONENT
        .replace(
            "{imports}",
            r#"
            (import "roomia:plugin/timer@0.1.0" (instance $timer
                (export "clear" (func (param "id" u32)))))
            (core func $clear (canon lower (func $timer "clear")))
            (core instance $imports (export "clear" (func $clear)))
        "#,
        )
        .replace(
            "{core_imports}",
            r#"(import "timer" "clear" (func $clear (param i32)))"#,
        )
        .replace("{instance_args}", r#"(with "timer" (instance $imports))"#)
        .replace("{pages}", "1")
        .replace("{extra}", "")
        .replace("{init}", "(call $clear (i32.const 1))");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin.wasm");
    write_component(&path, &wat);
    let mut load = load_request(path);
    load.declared.insert(Capability::Timer);

    let (mut runtime, _) = Runtime::load(load).unwrap();
    let reply = runtime.call(Call::Init);
    assert_eq!(reply.result, Err(HostError::Denied(Capability::Timer)));
    assert_eq!(
        reply.activity.denied,
        BTreeMap::from([(Capability::Timer, 1)])
    );
}

#[test]
fn binary_serves_calls_over_pipes_and_exits_on_eof() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin.wasm");
    write_component(&path, &component("", "", ""));

    let mut child = Command::new(env!("CARGO_BIN_EXE_roomia-plugin-host"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    write_frame(&mut input, &Request::Load(load_request(path))).unwrap();
    assert!(matches!(
        read_frame(&mut output).unwrap(),
        Some(Response::Loaded(Ok(_)))
    ));
    for request in [Call::Init, Call::OnEvent(Event::Timer(3)), Call::Shutdown] {
        write_frame(&mut input, &Request::Call(request)).unwrap();
        let Some(Response::Called(reply)) = read_frame(&mut output).unwrap() else {
            panic!("expected a call reply");
        };
        assert_eq!(reply.result, Ok(()));
    }
    drop(input);
    assert!(child.wait().unwrap().success());
    assert_eq!(read_frame::<Response>(&mut output).unwrap(), None);
}

#[test]
fn frames_reject_oversize_truncation_and_trailing_bytes() {
    let len = (MAX_FRAME_BYTES as u32 + 1).to_le_bytes();
    let mut oversized = Cursor::new(len);
    assert_eq!(
        read_frame::<Request>(&mut oversized).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert_eq!(oversized.position(), 4);
    for bytes in [&[1_u8][..], &[1, 0, 0, 0][..]] {
        assert_eq!(
            read_frame::<Request>(&mut &bytes[..]).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
    assert_eq!(
        read_frame::<Call>(&mut &[2, 0, 0, 0, 0, 0][..])
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    let mut output = Vec::new();
    assert_eq!(
        write_frame(&mut output, &vec![0u8; MAX_FRAME_BYTES])
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    assert!(output.is_empty());
}

#[test]
fn hello_component() {
    let example = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/hello");
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(|path| example.join(path))
        .unwrap_or_else(|| example.join("target"));
    let path = target_dir.join("wasm32-unknown-unknown/release/plugin.wasm");
    match path.try_exists() {
        Ok(false) => {
            eprintln!(
                "Skipping hello_component: {} is missing. Build it with examples/plugins/hello/build.sh.",
                path.display()
            );
            return;
        }
        result => assert!(result.unwrap()),
    }

    let mut load = load_request(path.clone());
    load.plugin_id = "hello".into();
    load.api = "0.1".into();
    load.limits.memory_mib = 64;
    load.declared = BTreeSet::from([Capability::Settings, Capability::Timer]);
    load.granted = load.declared.clone();
    load.settings
        .insert("name".into(), Value::Str("Host test".into()));
    let (mut runtime, _) = Runtime::load(load).unwrap();
    let init = runtime.call(Call::Init);
    assert_eq!(init.result, Ok(()));
    assert_eq!(init.activity.logs[0].message, "Hello, Host test!");
    let (&id, &interval) = init.activity.timers.first_key_value().unwrap();
    assert_eq!(interval, 1_000);
    let event = runtime.call(Call::OnEvent(Event::Timer(id)));
    assert_eq!(event.result, Ok(()));
    assert_eq!(event.activity.logs[0].message, "Hello from the timer!");
    assert!(event.activity.timers.is_empty());
    assert_eq!(runtime.call(Call::Shutdown).result, Ok(()));

    let mut load = load_request(path);
    load.limits.memory_mib = 64;
    load.declared = BTreeSet::from([Capability::Settings, Capability::Timer]);
    load.granted.insert(Capability::Settings);
    let (mut runtime, _) = Runtime::load(load).unwrap();
    let init = runtime.call(Call::Init);
    assert_eq!(
        init.result,
        Err(HostError::Guest("denied: timer capability denied".into()))
    );
    assert_eq!(
        init.activity.denied,
        BTreeMap::from([(Capability::Timer, 1)])
    );
    assert!(init.activity.timers.is_empty());
}
