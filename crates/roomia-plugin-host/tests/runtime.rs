use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Cursor};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use roomia_plugin_host::Runtime;
use roomia_plugin_host::frames::{
    API_VERSION, BrokerWait, Call, Capability, Event, HostError, Import, ImportValue, Limit,
    Limits, Load, MAX_REQUEST_FRAME_BYTES, MAX_RESPONSE_FRAME_BYTES, NetResponse, Request,
    Response, RoomInfo, Secret, Value, read_frame, write_frame,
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
                {on_event}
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
        .replace("{on_event}", "")
}

/// The shared WIT error type, which every capability import uses.
const TYPES_IMPORT: &str = r#"
    (import "roomia:plugin/types@0.1.0" (instance $types
        (type $error (variant (case "denied" string) (case "limit" string)
            (case "invalid" string) (case "unavailable" string) (case "failed" string)))
        (export "error" (type (eq $error)))))
    (alias export $types "error" (type $shared-error))
"#;

/// A memory and allocator the lowered imports write their results into.
const ABI_MODULE: &str = r#"
    (core module $abi
        (memory (export "memory") 1)
        (data (i32.const 16) "keytoken")
        (func (export "realloc") (param i32 i32 i32 i32) (result i32) i32.const 1024))
    (core instance $abi-instance (instantiate $abi))
    (alias core export $abi-instance "memory" (core memory $abi-memory))
    (alias core export $abi-instance "realloc" (core func $abi-realloc))
"#;

/// Traps unless the import result written at offset 32 is `err(denied(_))`.
/// The result tag is at 32 and the error case at 36.
const EXPECT_DENIED: &str = r#"
    (if (i32.ne (i32.load8_u (i32.const 32)) (i32.const 1)) (then unreachable))
    (if (i32.ne (i32.load8_u (i32.const 36)) (i32.const 0)) (then unreachable))
"#;

/// A component whose guest shares the ABI module's memory, so its imports can
/// return results, strings and lists. `lowered` ends with `$imports`, the core
/// instance the guest imports as "common".
fn abi_component(
    instances: &str,
    lowered: &str,
    core_imports: &str,
    init: &str,
    on_event: &str,
) -> String {
    COMPONENT
        .replace(
            "{imports}",
            &format!("{TYPES_IMPORT}{instances}{ABI_MODULE}{lowered}"),
        )
        .replace("{core_imports}", core_imports)
        .replace("{instance_args}", r#"(with "common" (instance $imports))"#)
        .replace(
            r#"(memory (export "memory") {pages})"#,
            r#"(import "common" "memory" (memory $memory 1)) (export "memory" (memory $memory))"#,
        )
        .replace("{extra}", "")
        .replace("{init}", init)
        .replace("{on_event}", on_event)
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
fn brokered_load_rejects_core_and_component_start_sections() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin.wasm");
    let core_start = timer_component().replace(
        "(func (export \"shutdown\"))",
        "(func (export \"shutdown\")) (func $start (call $timer-clear (i32.const 1) (i32.const 32))) (start $start)",
    );
    let component_start = component("", "", "").replacen(
        "(instance $exports",
        "(start $shutdown) (instance $exports",
        1,
    );
    let nested_start = format!("(component {core_start})");
    for wat in [core_start, component_start, nested_start] {
        write_component(&path, &wat);
        let mut child = Command::new(env!("CARGO_BIN_EXE_roomia-plugin-host"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut load = load_request(path.clone());
        load.declared.insert(Capability::Timer);
        load.granted.insert(Capability::Timer);
        write_frame(
            &mut child.stdin.take().unwrap(),
            &Request::BrokeredLoad(load),
        )
        .unwrap();
        let first: Option<Response> = read_frame(&mut child.stdout.take().unwrap()).unwrap();
        assert!(child.wait().unwrap().success());
        assert!(matches!(
            first,
            Some(Response::Loaded(Err(failure)))
                if failure.error == HostError::Load("WebAssembly start sections are not allowed".into())
        ));
    }
}

#[test]
fn component_file_over_eight_mib_is_rejected_before_parsing() {
    let module = tempfile::NamedTempFile::new().unwrap();
    let cap = 8 * 1024 * 1024;
    module.as_file().set_len(cap).unwrap();
    assert_eq!(
        roomia_plugin_host::read_component(module.path())
            .unwrap()
            .len() as u64,
        cap
    );
    module.as_file().set_len(cap + 1).unwrap();
    let failure = Runtime::load(load_request(module.path().into()))
        .err()
        .unwrap();
    assert!(matches!(failure.error, HostError::Load(message) if message.contains("exceeds 8 MiB")));
}

#[test]
fn at_most_four_tables_can_be_instantiated() {
    for count in [4, 5] {
        let wat = component("", &"(table 0 funcref)".repeat(count), "");
        let result = init_result(&wat, |_| {});
        if count == 4 {
            assert_eq!(result, Ok(()));
        } else {
            assert!(
                matches!(result, Err(HostError::Load(message)) if message.contains("table count too high"))
            );
        }
    }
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
fn undeclared_and_inexact_imports_are_refused_before_compilation() {
    for name in [
        "roomia:plugin/settings@0.1.0",
        "roomia:plugin/storage@0.1.0",
        "roomia:plugin/secrets@0.1.0",
        "roomia:plugin/room-status@0.1.0",
        "roomia:plugin/host@0.1.1",
        "roomia:plugin/net@0.1.0",
        "wasi:cli/environment@0.2.0",
    ] {
        let import = format!("(import \"{name}\" (instance))");
        // The core function body would also fail validation if it reached compilation.
        let wat = component(&import, "(func (i32.const 0))", "");
        assert_eq!(
            init_result(&wat, |_| {}),
            Err(HostError::UndeclaredImport(name.into()))
        );
    }
}

/// Init clears timer 1 and ignores the result. Each event clears it again and
/// traps unless that call was denied.
fn timer_component() -> String {
    abi_component(
        r#"
        (import "roomia:plugin/timer@0.1.0" (instance $timer
            (alias outer 1 $shared-error (type $error))
            (export "error" (type $exported-error (eq $error)))
            (type $result (result (error $exported-error)))
            (export "clear" (func (param "id" u32) (result $result)))))
        "#,
        r#"
        (core func $timer-clear (canon lower (func $timer "clear")
            (memory $abi-memory) (realloc $abi-realloc)))
        (core instance $imports
            (export "memory" (memory $abi-memory))
            (export "timer-clear" (func $timer-clear)))
        "#,
        r#"(import "common" "timer-clear" (func $timer-clear (param i32 i32)))"#,
        "(call $timer-clear (i32.const 1) (i32.const 32))",
        &format!("(call $timer-clear (i32.const 1) (i32.const 32)) {EXPECT_DENIED}"),
    )
}

#[test]
fn declared_timer_without_grant_is_linked_and_denied() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin.wasm");
    write_component(&path, &timer_component());
    let mut load = load_request(path);
    load.declared.insert(Capability::Timer);

    let (mut runtime, _) = Runtime::load(load).unwrap();
    // A denied call returns the error to the plugin, which keeps running.
    for call in [Call::Init, Call::OnEvent(Event::RoomChanged)] {
        let reply = runtime.call(call);
        assert_eq!(reply.result, Ok(()));
        assert_eq!(
            reply.activity.denied,
            BTreeMap::from([(Capability::Timer, 1)])
        );
    }
    assert_eq!(runtime.call(Call::Shutdown).result, Ok(()));
}

const STORAGE_GET: &str = "(call $storage-get (i32.const 16) (i32.const 3) (i32.const 32))";

fn storage_component(init: &str, on_event: &str) -> String {
    abi_component(
        r#"
        (import "roomia:plugin/storage@0.1.0" (instance $storage
            (alias outer 1 $shared-error (type $error))
            (export "error" (type $exported-error (eq $error)))
            (type $bytes (list u8))
            (type $value (option $bytes))
            (type $result (result $value (error $exported-error)))
            (export "get" (func (param "key" string) (result $result)))))
        "#,
        r#"
        (core func $storage-get (canon lower (func $storage "get")
            (memory $abi-memory) (realloc $abi-realloc)))
        (core instance $imports
            (export "memory" (memory $abi-memory))
            (export "storage-get" (func $storage-get)))
        "#,
        r#"(import "common" "storage-get" (func $storage-get (param i32 i32 i32)))"#,
        init,
        on_event,
    )
}

#[test]
fn denied_storage_get_returns_the_error_and_the_plugin_keeps_running() {
    let get = format!("{STORAGE_GET} {EXPECT_DENIED}");
    let wat = storage_component(&get, &get);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin.wasm");
    write_component(&path, &wat);
    let mut load = load_request(path);
    load.declared.insert(Capability::Storage);

    let (mut runtime, _) = Runtime::load(load).unwrap();
    for call in [
        Call::Init,
        Call::OnEvent(Event::Revoked("storage".into())),
        Call::OnEvent(Event::RoomChanged),
    ] {
        let reply = runtime.call(call);
        assert_eq!(reply.result, Ok(()));
        assert_eq!(
            reply.activity.denied,
            BTreeMap::from([(Capability::Storage, 1)])
        );
    }
    assert_eq!(runtime.call(Call::Shutdown).result, Ok(()));
}

#[test]
fn ask_each_time_pauses_the_deadline_but_guest_execution_still_times_out() {
    let wat = storage_component(
        &format!("{STORAGE_GET} {STORAGE_GET}"),
        &format!("{STORAGE_GET} (loop $again (br $again))"),
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin.wasm");
    write_component(&path, &wat);
    let mut load = load_request(path);
    load.declared.insert(Capability::Storage);
    load.granted.insert(Capability::Storage);
    load.limits.call_ms = 100;
    load.limits.fuel_per_call = 100_000_000_000;

    let mut child = Command::new(env!("CARGO_BIN_EXE_roomia-plugin-host"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    write_frame(&mut input, &Request::BrokeredLoad(load)).unwrap();
    assert!(matches!(
        read_frame(&mut output).unwrap(),
        Some(Response::Loaded(Ok(_)))
    ));
    for (call, prompts, expected) in [
        (Call::Init, 2, Ok(())),
        (
            Call::OnEvent(Event::RoomChanged),
            1,
            Err(HostError::Limit(Limit::Deadline)),
        ),
    ] {
        write_frame(&mut input, &Request::Call(call)).unwrap();
        for _ in 0..prompts {
            assert_eq!(
                read_frame(&mut output).unwrap(),
                Some(Response::Import(Import::StorageGet("key".into())))
            );
            // Simulate the broker asking for approval on each access.
            {
                let _wait = BrokerWait::start();
                std::thread::sleep(Duration::from_millis(150));
            }
            write_frame(
                &mut input,
                &Request::ImportResult(Ok(ImportValue::Bytes(None))),
            )
            .unwrap();
        }
        let Some(Response::Called(reply)) = read_frame(&mut output).unwrap() else {
            panic!("expected a call reply");
        };
        assert_eq!(reply.result, expected);
    }
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn brokered_host_checks_again_after_a_grant_is_revoked() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin.wasm");
    write_component(&path, &timer_component());
    let mut load = load_request(path);
    load.declared.insert(Capability::Timer);

    let mut child = Command::new(env!("CARGO_BIN_EXE_roomia-plugin-host"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    write_frame(&mut input, &Request::BrokeredLoad(load)).unwrap();
    assert!(matches!(
        read_frame(&mut output).unwrap(),
        Some(Response::Loaded(Ok(_)))
    ));
    // After the revocation the broker answers denied. The plugin gets the
    // error (its event handler traps otherwise) and keeps running.
    for (call, decision) in [
        (Call::Init, Ok(ImportValue::Unit)),
        (
            Call::OnEvent(Event::Revoked("timer".into())),
            Err(HostError::Denied(Capability::Timer)),
        ),
    ] {
        write_frame(&mut input, &Request::Call(call)).unwrap();
        assert_eq!(
            read_frame(&mut output).unwrap(),
            Some(Response::Import(Import::TimerClear(1)))
        );
        write_frame(&mut input, &Request::ImportResult(decision)).unwrap();
        let Some(Response::Called(reply)) = read_frame(&mut output).unwrap() else {
            panic!("expected a call reply");
        };
        assert_eq!(reply.result, Ok(()));
    }
    write_frame(&mut input, &Request::Call(Call::Shutdown)).unwrap();
    let Some(Response::Called(reply)) = read_frame(&mut output).unwrap() else {
        panic!("expected a call reply");
    };
    assert_eq!(reply.result, Ok(()));
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn brokered_guest_calls_storage_secrets_and_room_status() {
    let wat = abi_component(
        r#"
        (import "roomia:plugin/storage@0.1.0" (instance $storage
            (alias outer 1 $shared-error (type $error))
            (export "error" (type $exported-error (eq $error)))
            (type $bytes (list u8))
            (type $value (option $bytes))
            (type $result (result $value (error $exported-error)))
            (export "get" (func (param "key" string) (result $result)))))
        (import "roomia:plugin/secrets@0.1.0" (instance $secrets
            (alias outer 1 $shared-error (type $error))
            (export "error" (type $exported-error (eq $error)))
            (type $value (result string (error $exported-error)))
            (export "get" (func (param "name" string) (result $value)))))
        (import "roomia:plugin/room-status@0.1.0" (instance $room
            (alias outer 1 $shared-error (type $error))
            (export "error" (type $exported-error (eq $error)))
            (type $info (record (field "name" string)
                (field "chairs-busy" u8) (field "chairs-total" u8)))
            (export "room-info" (type $room-info (eq $info)))
            (type $result (result $room-info (error $exported-error)))
            (export "room" (func (result $result)))))
        "#,
        r#"
        (core func $storage-get (canon lower (func $storage "get")
            (memory $abi-memory) (realloc $abi-realloc)))
        (core func $secret-get (canon lower (func $secrets "get")
            (memory $abi-memory) (realloc $abi-realloc)))
        (core func $room-get (canon lower (func $room "room")
            (memory $abi-memory) (realloc $abi-realloc)))
        (core instance $imports
            (export "memory" (memory $abi-memory))
            (export "storage-get" (func $storage-get))
            (export "secret-get" (func $secret-get))
            (export "room-get" (func $room-get)))
        "#,
        r#"
        (import "common" "storage-get" (func $storage-get (param i32 i32 i32)))
        (import "common" "secret-get" (func $secret-get (param i32 i32 i32)))
        (import "common" "room-get" (func $room-get (param i32)))
        "#,
        // Each result is written at offset 32 and must be `ok`.
        r#"
        (call $storage-get (i32.const 16) (i32.const 3) (i32.const 32))
        (if (i32.ne (i32.load8_u (i32.const 32)) (i32.const 0)) (then unreachable))
        (call $secret-get (i32.const 19) (i32.const 5) (i32.const 32))
        (if (i32.ne (i32.load8_u (i32.const 32)) (i32.const 0)) (then unreachable))
        (call $room-get (i32.const 32))
        (if (i32.ne (i32.load8_u (i32.const 32)) (i32.const 0)) (then unreachable))
        "#,
        "",
    );
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin.wasm");
    write_component(&path, &wat);
    let mut load = load_request(path);
    load.declared = BTreeSet::from([
        Capability::Storage,
        Capability::Secrets,
        Capability::RoomStatus,
    ]);

    let mut child = Command::new(env!("CARGO_BIN_EXE_roomia-plugin-host"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    write_frame(&mut input, &Request::BrokeredLoad(load)).unwrap();
    let response = read_frame(&mut output).unwrap();
    assert!(
        matches!(response, Some(Response::Loaded(Ok(_)))),
        "{response:?}"
    );
    write_frame(&mut input, &Request::Call(Call::Init)).unwrap();
    for (call, reply) in [
        (
            Import::StorageGet("key".into()),
            ImportValue::Bytes(Some(vec![42])),
        ),
        (
            Import::SecretGet("token".into()),
            ImportValue::Secret(Secret("sample".into())),
        ),
        (
            Import::Room,
            ImportValue::Room(RoomInfo {
                name: "room".into(),
                chairs_busy: 0,
                chairs_total: 1,
            }),
        ),
    ] {
        assert_eq!(
            read_frame(&mut output).unwrap(),
            Some(Response::Import(call))
        );
        write_frame(&mut input, &Request::ImportResult(Ok(reply))).unwrap();
    }
    let Some(Response::Called(reply)) = read_frame(&mut output).unwrap() else {
        panic!("expected a call reply");
    };
    assert_eq!(reply.result, Ok(()));
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn shared_types_do_not_allow_an_undeclared_timer_function() {
    let wat = component(
        r#"(import "roomia:plugin/types@0.1.0" (instance (export "clear" (func))))"#,
        "",
        "",
    );
    assert_eq!(
        init_result(&wat, |_| {}),
        Err(HostError::UndeclaredImport(
            "roomia:plugin/types@0.1.0".into()
        ))
    );
    assert_eq!(
        init_result(&timer_component(), |load| {
            load.declared.insert(Capability::Storage);
        }),
        Err(HostError::UndeclaredImport(
            "roomia:plugin/timer@0.1.0".into()
        ))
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

#[cfg(target_os = "linux")]
#[test]
fn linux_limits_keep_the_host_serving_with_rlimit_nofile_and_seccomp() {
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
    // Both limits were applied before the component loaded: the soft
    // RLIMIT_NOFILE is 16 and a seccomp filter (mode 2) is installed.
    let pid = child.id();
    let limits = fs::read_to_string(format!("/proc/{pid}/limits")).unwrap();
    let nofile = limits
        .lines()
        .find(|line| line.starts_with("Max open files"))
        .unwrap();
    assert_eq!(nofile.split_whitespace().nth(3), Some("16"), "{nofile}");
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    assert!(status.lines().any(|line| line == "Seccomp:\t2"), "{status}");
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn frames_reject_oversize_truncation_and_trailing_bytes() {
    // Each direction has its own cap, checked on the length prefix.
    for (max, frame) in [
        (MAX_REQUEST_FRAME_BYTES, "request"),
        (MAX_RESPONSE_FRAME_BYTES, "response"),
    ] {
        let mut oversized = Cursor::new((max as u32 + 1).to_le_bytes());
        let error = if frame == "request" {
            read_frame::<Request>(&mut oversized).unwrap_err()
        } else {
            read_frame::<Response>(&mut oversized).unwrap_err()
        };
        assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{frame}");
        assert_eq!(oversized.position(), 4, "{frame}");
    }
    for bytes in [&[1_u8][..], &[1, 0, 0, 0][..]] {
        assert_eq!(
            read_frame::<Request>(&mut &bytes[..]).unwrap_err().kind(),
            io::ErrorKind::UnexpectedEof
        );
    }
    // `Request::Call(Call::Init)` followed by one more byte.
    assert_eq!(
        read_frame::<Request>(&mut &[3, 0, 0, 0, 1, 0, 0][..])
            .unwrap_err()
            .kind(),
        io::ErrorKind::InvalidData
    );
    let mut output = Vec::new();
    let oversized = Request::ImportResult(Ok(ImportValue::NetResponse(NetResponse {
        status: 200,
        headers: Vec::new(),
        body: vec![0; MAX_REQUEST_FRAME_BYTES],
    })));
    assert_eq!(
        write_frame(&mut output, &oversized).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    let oversized = Response::Import(Import::StorageSet(
        "key".into(),
        vec![0; MAX_RESPONSE_FRAME_BYTES],
    ));
    assert_eq!(
        write_frame(&mut output, &oversized).unwrap_err().kind(),
        io::ErrorKind::InvalidData
    );
    assert!(output.is_empty());
}

#[test]
fn runtime_refuses_a_broker_reply_with_a_list_over_its_bound() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugin.wasm");
    write_component(&path, &timer_component());
    let mut load = load_request(path);
    load.declared.insert(Capability::Timer);

    let mut child = Command::new(env!("CARGO_BIN_EXE_roomia-plugin-host"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let mut output = child.stdout.take().unwrap();
    write_frame(&mut input, &Request::BrokeredLoad(load)).unwrap();
    assert!(matches!(
        read_frame(&mut output).unwrap(),
        Some(Response::Loaded(Ok(_)))
    ));
    write_frame(&mut input, &Request::Call(Call::Init)).unwrap();
    assert_eq!(
        read_frame(&mut output).unwrap(),
        Some(Response::Import(Import::TimerClear(1)))
    );
    // A protocol fault: the import traps instead of returning to the plugin.
    let keys = vec![String::new(); roomia_plugin_host::frames::MAX_KEYS + 1];
    write_frame(
        &mut input,
        &Request::ImportResult(Ok(ImportValue::Keys(keys))),
    )
    .unwrap();
    let Some(Response::Called(reply)) = read_frame(&mut output).unwrap() else {
        panic!("expected a call reply");
    };
    assert!(
        matches!(reply.result, Err(HostError::Trap(_))),
        "{:?}",
        reply.result
    );
    drop(input);
    assert!(child.wait().unwrap().success());
}

#[test]
fn hello_component() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let sdk = root.join("crates/roomia-plugin-sdk");
    let example = root.join("examples/plugins/hello");
    let inputs = [
        root.join("wit"),
        sdk.join("src"),
        sdk.join("Cargo.toml"),
        example.join("src"),
        example.join("Cargo.toml"),
    ];
    let target_dir = std::env::var_os("CARGO_TARGET_DIR")
        .map(|path| example.join(path))
        .unwrap_or_else(|| example.join("target"));
    let path = target_dir.join("wasm32-unknown-unknown/release/plugin.wasm");
    if wasm_is_stale(&path, &inputs).expect("checking hello plugin timestamps")
        && !build_hello(&example, &path)
    {
        return;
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
    // Without a broker nothing sends timer events. The runtime numbers the
    // plugin's timers from 1.
    let event = runtime.call(Call::OnEvent(Event::Timer(1)));
    assert_eq!(event.result, Ok(()));
    assert_eq!(event.activity.logs[0].message, "Hello from the timer!");
    assert_eq!(runtime.call(Call::Shutdown).result, Ok(()));

    let mut load = load_request(path.clone());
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

    // A denied setting is an error the plugin handles: it uses its default.
    let mut load = load_request(path);
    load.limits.memory_mib = 64;
    load.declared = BTreeSet::from([Capability::Settings, Capability::Timer]);
    load.granted.insert(Capability::Timer);
    load.settings
        .insert("name".into(), Value::Str("Host test".into()));
    let (mut runtime, _) = Runtime::load(load).unwrap();
    let init = runtime.call(Call::Init);
    assert_eq!(init.result, Ok(()));
    assert_eq!(init.activity.logs[0].message, "Hello, Roomia!");
    assert_eq!(
        init.activity.denied,
        BTreeMap::from([(Capability::Settings, 1)])
    );
}

fn build_hello(example: &Path, output: &Path) -> bool {
    let wasm_tools = std::env::var_os("WASM_TOOLS")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            std::env::var_os("HOME")
                .map(|home| PathBuf::from(home).join(".local/bin/wasm-tools"))
                .filter(|path| path.is_file())
                .unwrap_or_else(|| PathBuf::from("wasm-tools"))
        });
    let version = match Command::new(&wasm_tools)
        .arg("--version")
        .current_dir(example)
        .status()
    {
        Ok(status) => status,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            eprintln!("Skipping hello_component: wasm-tools is missing.");
            return false;
        }
        Err(err) => panic!("starting wasm-tools: {err}"),
    };
    assert!(version.success(), "wasm-tools --version failed");

    let target = "wasm32-unknown-unknown";
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let libdir = Command::new(rustc)
        .args(["--target", target, "--print", "target-libdir"])
        .current_dir(example)
        .output()
        .expect("running rustc to find the wasm32 target");
    assert!(
        libdir.status.success(),
        "rustc failed: {}",
        String::from_utf8_lossy(&libdir.stderr)
    );
    let libdir = String::from_utf8(libdir.stdout).unwrap();
    let has_core = match std::fs::read_dir(libdir.trim()) {
        Ok(entries) => entries.map(Result::unwrap).any(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            name.starts_with("libcore-") && name.ends_with(".rlib")
        }),
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => panic!("reading the Rust target libraries: {err}"),
    };
    if !has_core {
        eprintln!("Skipping hello_component: the Rust target {target} is missing.");
        return false;
    }

    let build = Command::new("sh")
        .arg("build.sh")
        .current_dir(example)
        .env("WASM_TOOLS", wasm_tools)
        .output()
        .expect("running examples/plugins/hello/build.sh");
    assert!(
        build.status.success(),
        "examples/plugins/hello/build.sh failed ({}):\n{}\n{}",
        build.status,
        String::from_utf8_lossy(&build.stdout),
        String::from_utf8_lossy(&build.stderr)
    );
    assert!(
        output.is_file(),
        "build did not produce {}",
        output.display()
    );
    true
}

/// True when the wasm is missing or older than any input file.
fn wasm_is_stale(output: &Path, inputs: &[PathBuf]) -> io::Result<bool> {
    let built = match fs::metadata(output) {
        Ok(metadata) => metadata.modified()?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(true),
        Err(err) => return Err(err),
    };
    for input in inputs {
        if newer_than(input, built)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn newer_than(path: &Path, built: SystemTime) -> io::Result<bool> {
    let metadata = fs::symlink_metadata(path)?;
    if !metadata.is_dir() {
        return Ok(metadata.modified()? > built);
    }
    for entry in fs::read_dir(path)? {
        if newer_than(&entry?.path(), built)? {
            return Ok(true);
        }
    }
    Ok(false)
}

#[test]
fn wasm_is_stale_when_missing_or_older_than_an_input() {
    use std::time::{Duration, UNIX_EPOCH};

    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("plugin.wasm");
    let inputs = [dir.path().join("wit"), dir.path().join("Cargo.toml")];
    let nested = inputs[0].join("roomia-plugin");
    fs::create_dir_all(&nested).unwrap();
    let older = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
    let newer = older + Duration::from_secs(60);
    let wit = fs::File::create(nested.join("plugin.wit")).unwrap();
    wit.set_modified(newer).unwrap();
    let manifest = fs::File::create(&inputs[1]).unwrap();
    manifest.set_modified(older).unwrap();

    assert!(wasm_is_stale(&output, &inputs).unwrap());
    let wasm = fs::File::create(&output).unwrap();
    wasm.set_modified(older).unwrap();
    assert!(wasm_is_stale(&output, &inputs).unwrap());
    wasm.set_modified(newer).unwrap();
    assert!(!wasm_is_stale(&output, &inputs).unwrap());
    manifest
        .set_modified(newer + Duration::from_secs(60))
        .unwrap();
    assert!(wasm_is_stale(&output, &inputs).unwrap());
    wasm.set_modified(newer + Duration::from_secs(120)).unwrap();
    assert!(!wasm_is_stale(&output, &inputs).unwrap());
}
