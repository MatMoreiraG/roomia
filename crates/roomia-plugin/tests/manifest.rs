use std::path::Path;

use roomia_plugin::manifest::{MAX_BYTES, Manifest};

const HELLO: &str = include_str!("../../../examples/plugins/hello/manifest.toml");

const PROVIDES_ONLY: &str = r#"
schema = 1
id = "solar-data"
name = "Solar data"
version = "1.0.0"
kind = "plugin"
description = "Adds a planet."
code_license = "MIT OR Apache-2.0"
api = "0.1"
platforms = ["linux"]

[provides]
planet = "planet.toml"
"#;

#[test]
fn the_hello_example_passes() {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/plugins/hello/manifest.toml");
    let manifest = Manifest::read(&path).unwrap();
    assert_eq!(manifest.id, "hello");
    assert_eq!(manifest.module.as_deref(), Some("hello.wasm"));
    assert_eq!(manifest.lease_days, 3);
    assert_eq!(manifest.limits.memory_mib, 64);
    assert_eq!(manifest.limits.call_ms, 50);
    let settings = manifest.settings.unwrap();
    assert_eq!(settings["greeting"].as_str(), Some("Hello, room!"));
}

#[test]
fn a_provides_only_plugin_can_omit_the_module() {
    let manifest = Manifest::parse(Path::new("manifest.toml"), PROVIDES_ONLY).unwrap();
    assert!(manifest.module.is_none());
    assert!(manifest.module_sha256.is_none());
    assert_eq!(
        manifest.provides.unwrap().planet.as_deref(),
        Some("planet.toml")
    );
}

#[test]
fn a_manifest_can_declare_build_details_and_scoped_permissions() {
    let text = HELLO
        .replace(
            "api = \"0.1\"",
            r#"api = "0.1"
min_roomia = "0.13.0"
source = "https://example.org/plugins/hello.git"
homepage = "https://example.org/hello"
lease_days = 2"#,
        )
        .replace(
            "common = [\"settings\", \"timer\"]",
            r#"common = ["settings", "timer", "surface", "data"]
dangerous = ["net", "notes", "jobs", "files"]"#,
        )
        + r#"

[build]
rev = "4b1d9c0e7a2f3b6d8e1c4a5f9b0d2e7c3a6f8b1d"
toolchain = "1.93.0"
target = "wasm32-unknown-unknown"
command = "cargo build --locked"
output = "target/hello.wasm"

[permissions.net]
hosts = ["api.example.org"]
requests_per_minute = 10
megabytes_per_day = 5

[permissions.notes]
folders = ["decisions"]

[permissions.jobs]
agents = ["codex"]
max_per_day = 2

[permissions.files]
paths = ["reports"]

[surface]
title = "Hello"
min_width = 128
min_height = 64

[data]
files = ["planet.toml"]

[provides]
theme = "theme.toml"
icons = "icons"
planet = "planet.toml"
continents = "continents"

[paid]
license = "ed25519:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="
price = "4.00 USD"

[limits]
memory_mib = 128
call_ms = 100
"#;
    let manifest = Manifest::parse_marketplace(Path::new("manifest.toml"), &text).unwrap();
    assert_eq!(manifest.lease_days, 2);
    assert_eq!(manifest.permissions.net.unwrap().requests_per_minute, 10);
    assert_eq!(manifest.permissions.jobs.unwrap().max_per_day, 2);
    assert_eq!(manifest.build.unwrap().output, "target/hello.wasm");
    assert_eq!(manifest.surface.unwrap().min_width, 128);
    assert_eq!(manifest.limits.memory_mib, 128);

    let wasi = text.replace("wasm32-unknown-unknown", "wasm32-wasip2");
    let problems = Manifest::parse_marketplace(Path::new("manifest.toml"), &wasi).unwrap_err();
    assert_eq!(problems.len(), 1, "{problems:?}");
    assert_eq!(
        problems[0].message,
        "build.target has an invalid value \"wasm32-wasip2\""
    );
    assert_eq!(
        problems[0].suggestion,
        "Use wasm32-unknown-unknown. Roomia has no WASI: the runtime refuses every wasi import."
    );
}

#[test]
fn control_characters_in_a_key_are_escaped_in_the_problem() {
    let text = PROVIDES_ONLY.to_owned()
        + r#"
"pla\u001b[31mnet" = "x"

[settings]
"a\nb" = {}
"#;
    let problems = Manifest::parse(Path::new("manifest.toml"), &text).unwrap_err();
    for expected in [
        r"unknown field `provides.pla\u{1b}[31mnet`",
        r"settings.a\nb has an unsupported default type",
    ] {
        assert!(
            problems.iter().any(|problem| problem.message == expected),
            "expected {expected:?}, got {problems:?}"
        );
    }
    for problem in &problems {
        assert!(
            !problem.message.chars().any(char::is_control)
                && !problem.suggestion.chars().any(char::is_control),
            "{problem:?}"
        );
    }
}

#[test]
fn plugin_secrets_are_refused_and_say_they_were_removed() {
    let permission = HELLO.replace(
        "common = [\"settings\", \"timer\"]",
        "common = [\"settings\", \"timer\", \"secrets\"]",
    );
    let dangerous = HELLO.replace(
        "common = [\"settings\", \"timer\"]",
        "common = [\"settings\", \"timer\"]\ndangerous = [\"secrets\"]",
    );
    let table = format!("{HELLO}\n[secrets.names]\napi_key = 'API key'\n");
    for text in [permission, dangerous, table] {
        let problems = Manifest::parse(Path::new("manifest.toml"), &text).unwrap_err();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert!(
            problems[0]
                .message
                .contains("plugin secrets were removed from Roomia"),
            "{problems:?}"
        );
        assert!(problems[0].line > 1, "{problems:?}");
        assert!(
            problems[0].suggestion.contains("Remove the secrets"),
            "{problems:?}"
        );
    }
}

#[test]
fn ten_bad_manifests_report_the_problem_and_suggestion() {
    let cases = [
        (
            "unknown keys",
            HELLO.replace("name = ", "nmae = ") + "\n[limits]\nmemroy_mib = 64\n",
            vec![
                ("unknown field `nmae`", "Did you mean `name`?"),
                (
                    "unknown field `limits.memroy_mib`",
                    "Did you mean `memory_mib`?",
                ),
            ],
        ),
        (
            "id",
            HELLO.replace("id = \"hello\"", &format!("id = \"1_{}\"", "a".repeat(40))),
            vec![("id has an invalid value", "at most 40 lowercase letters")],
        ),
        (
            "text that hides what is around it",
            HELLO
                .replace("name = \"Hello\"", "name = \"Hello\\u001b[2J\"")
                .replace("Roomia contributors", "a\\u202eb")
                .replace("Greets the room.", "line\\u2066"),
            vec![
                ("name has an invalid value", "no control"),
                ("authors has an invalid entry", "no control"),
                ("description has an invalid value", "no control"),
            ],
        ),
        (
            "a host in look-alike letters",
            HELLO
                .split("[build]")
                .next()
                .unwrap()
                .replace("common = [", "dangerous = [\"net\"]\ncommon = [")
                + "\n[permissions.net]\nhosts = [\"\u{430}pi.example.org\"]\n\
                   requests_per_minute = 1\nmegabytes_per_day = 1\n",
            vec![("permissions.net.hosts has an invalid entry", "xn--")],
        ),
        (
            "a name that fills the dialog",
            HELLO.replace(
                "name = \"Hello\"",
                &format!("name = \"{}\"", "a".repeat(65)),
            ),
            vec![("name has an invalid value", "at most 64 characters")],
        ),
        (
            "version",
            HELLO.replace("version = \"0.1.0\"", "version = \"0.1.0-01\""),
            vec![("version has an invalid value", "Use SemVer")],
        ),
        (
            "kind, description and limits",
            HELLO
                .replace("kind = \"plugin\"", "kind = \"theme\"")
                .replace(
                    "description = \"Greets the room.\"",
                    &format!("description = \"{}\"", "é".repeat(161)),
                )
                + "\n[limits]\ncall_ms = 1001\n",
            vec![
                ("kind has an invalid value", "Use one of plugin, connector."),
                ("description has an invalid value", "at most 160 characters"),
                (
                    "limits.call_ms must be an integer from 1 to 1000",
                    "Set limits.call_ms",
                ),
            ],
        ),
        (
            "platform and lease",
            HELLO
                .replace("\"macos\"", "\"darwin\"")
                .replace("platforms = ", "lease_days = 4\nplatforms = "),
            vec![
                (
                    "platforms has an invalid entry \"darwin\"",
                    "Use one of linux, windows, macos.",
                ),
                (
                    "lease_days must be an integer from 1 to 3",
                    "Set lease_days",
                ),
            ],
        ),
        (
            "never permissions",
            HELLO.replace(
                "common = [\"settings\", \"timer\"]",
                "common = [\"logins\", \"renderer\"]\ndangerous = [\"process\", \"room-config\"]",
            ),
            vec![
                ("requests never permission \"logins\"", "Remove \"logins\""),
                (
                    "requests never permission \"renderer\"",
                    "Remove \"renderer\"",
                ),
                (
                    "requests never permission \"process\"",
                    "Remove \"process\"",
                ),
                (
                    "requests never permission \"room-config\"",
                    "Remove \"room-config\"",
                ),
            ],
        ),
        (
            "permission scope",
            HELLO.replace(
                "common = [\"settings\", \"timer\"]",
                "common = [\"net\"]\ndangerous = [\"files\"]",
            ) + "\n[permissions.files]\npaths = [\"../outside\"]\n",
            vec![
                (
                    "permissions.common has an invalid entry \"net\"",
                    "Move \"net\" to permissions.dangerous.",
                ),
                (
                    "permissions.files.paths has an invalid entry",
                    "no parent traversal",
                ),
            ],
        ),
        (
            "missing module",
            PROVIDES_ONLY.replace("kind = \"plugin\"", "kind = \"connector\""),
            vec![("module is required", "Add module.")],
        ),
        (
            "missing hash",
            HELLO
                .lines()
                .filter(|line| !line.starts_with("module_sha256"))
                .collect::<Vec<_>>()
                .join("\n"),
            vec![("module_sha256 is required", "Add module_sha256.")],
        ),
        (
            "file size",
            format!("{HELLO}\n#{}", "x".repeat(MAX_BYTES)),
            vec![("the manifest exceeds 64 KiB", "at most 65,536 bytes")],
        ),
    ];
    let path = Path::new("test-plugin/manifest.toml");

    for (name, text, expected) in cases {
        let problems = Manifest::parse(path, &text).expect_err(name);
        for (message, suggestion) in expected {
            assert!(
                problems.iter().any(|problem| {
                    problem.file == path
                        && problem.line > 0
                        && problem.message.contains(message)
                        && problem.suggestion.contains(suggestion)
                }),
                "{name}: expected {message:?} and {suggestion:?}, got {problems:?}"
            );
        }
        if name == "unknown keys" {
            let lines: Vec<_> = problems
                .iter()
                .filter(|problem| problem.message.starts_with("unknown field"))
                .map(|problem| problem.line)
                .collect();
            assert_eq!(lines, [3, text.lines().count()]);
        }
    }
}
