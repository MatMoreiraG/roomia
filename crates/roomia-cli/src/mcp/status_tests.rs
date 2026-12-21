use roomia_core::platform::os::fs::FileLock as _;
use std::{fs, path::Path};

#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};

use chrono::TimeDelta;

use super::*;

#[cfg(unix)]
#[test]
fn room_status_matches_legacy_snapshots() {
    crate::with_test_home(
        "mcp::status_tests::room_status_matches_legacy_snapshots",
        |home| {
            compare_status(home).unwrap();
        },
    );
}

#[test]
fn room_status_includes_active_phase_text() {
    crate::with_test_home(
        "mcp::status_tests::room_status_includes_active_phase_text",
        |home| {
            let room = Room::init(home.join("room")).unwrap();
            let jobs = room.path().join("jobs");
            fs::create_dir_all(&jobs).unwrap();
            let record = json!({
                "id": "working", "chair": 1, "agent": "codex", "status": "running",
                "started": Utc::now(), "pid": u32::MAX - 1, "task": "Apply the fix",
                "phase": "fixing round 2 (1200 tokens spent)",
            });
            fs::write(
                jobs.join("working.json"),
                serde_json::to_vec(&record).unwrap(),
            )
            .unwrap();
            let lock = fs::File::create(jobs.join("working.run")).unwrap();
            lock.lock_file().unwrap();
            for compact in [true, false] {
                let status = room_status(&room, compact, 1, None).unwrap();
                assert_eq!(status["jobs"][0]["label"], "chair 1");
                assert_eq!(status["jobs"][0]["phase"], record["phase"]);
            }
        },
    );
}

#[cfg(unix)]
fn compare_status(home: &Path) -> Result<()> {
    // The snapshots show the senior role on, its default where a real sandbox exists. Elsewhere
    // it starts off and every agent's role lists differ.
    if !roomia_core::roles::SENIOR_DEFAULT {
        return Ok(());
    }
    let cache = home.join("cache/roomia");
    fs::create_dir_all(&cache)?;
    fs::write(
        cache.join("copilot-quota.json"),
        r#"{"unverified":"fixture reading"}"#,
    )?;
    let empty = Room::init(home.join("empty"))?;
    fs::write(empty.path().join("routing.toml"), "")?;
    // The chair count is automatic when unset, which depends on the machine; pin it.
    fs::write(empty.path().join("room.toml"), "[room]\nchairs = 4\n")?;

    let room = Room::init(home.join("room"))?;
    let workspace = home.join("project");
    let alias = home.join("project-link");
    fs::create_dir(&workspace)?;
    symlink(&workspace, &alias)?;
    fs::write(
        room.path().join("room.toml"),
        format!("workspace = {alias:?}\n[room]\nchairs = 4\n[profile]\nname = 'fixture'\n"),
    )?;
    let routing = room.path().join("routing.toml");
    let defaults = fs::read_to_string(&routing)?;
    fs::write(
        routing,
        format!("{defaults}\n[review]\nadapter = 'codex'\n"),
    )?;
    fs::write(
        room.path().join("sessions.json"),
        r#"{"codex":"session-1"}"#,
    )?;
    fs::write(room.path().join("board.md"), "# Status fixture\n")?;
    fs::write(
        room.path().join("minutes.md"),
        "# Minutes\n\n## 2020-01-01T12:00:00Z — leader\n\nEarlier\n\n## 2020-01-01T13:00:00Z — leader\n\nLatest\n",
    )?;
    let room = Room::open(room.path())?;
    let config = home.join(".config/roomia");
    fs::create_dir_all(config.join("profiles"))?;
    fs::write(config.join("profiles/fixture.toml"), "[room]\nchairs = 2\n")?;
    fs::write(
        config.join("names.json"),
        r#"{"codex":"primary","review":"reviewer"}"#,
    )?;
    let executable = home.join("codex");
    fs::write(&executable, b"#!/bin/sh\nexit 0\n")?;
    fs::set_permissions(executable, fs::Permissions::from_mode(0o755))?;

    let jobs = room.path().join("jobs");
    fs::create_dir(&jobs)?;
    let started = Utc::now() - TimeDelta::minutes(10);
    let mut locks = Vec::new();
    let mut records = Vec::new();
    for (id, state, chair) in [
        ("running", "running", Some(1)),
        ("queued", "queued", None),
        ("merging", "merging", Some(2)),
        ("parked", "blocked", Some(3)),
        ("dead", "running", Some(4)),
        ("handoff", "handoff", None),
    ] {
        let mut record = json!({
            "id": id, "status": state, "chair": chair, "agent": "codex",
            "started": started, "pid": u32::MAX - 1, "task": "Do the work\nMore detail",
        });
        if id == "merging" {
            // Running and merging share a display rank. Give them a defined order.
            record["started"] = json!(started + TimeDelta::seconds(1));
        }
        if ["running", "queued", "merging"].contains(&id) {
            let lock = fs::File::create(jobs.join(format!("{id}.run")))?;
            lock.lock_file()?;
            locks.push(lock);
        }
        if id == "parked" {
            record["merge"] = json!({"state": "parked", "reason": "dirty checkout"});
            record["finished"] = json!(started + TimeDelta::minutes(2));
        }
        if id == "handoff" {
            record["handoff"] = json!(true);
            let results = room.path().join("deliverables/handoff");
            fs::create_dir_all(&results)?;
            let result = results.join("handoff.result.md");
            fs::write(&result, "Result")?;
            fs::File::open(result)?.set_modified((started + TimeDelta::minutes(5)).into())?;
        }
        let path = jobs.join(format!("{id}.json"));
        records.push((path, serde_json::to_vec(&record)?));
    }

    let snapshots: Value = serde_json::from_str(
        &include_str!("../../tests/fixtures/room-status.json")
            .replace("$FIXTURE", home.to_str().unwrap()),
    )?;
    for (name, fixture) in [("empty", &empty), ("room", &room)] {
        for (mode, compact) in [("full", false), ("compact", true)] {
            if name == "room" {
                for (path, record) in &records {
                    fs::write(path, record)?;
                }
            }
            let expected = [
                &snapshots["shared"],
                &snapshots[name]["shared"],
                &snapshots[name][mode],
            ]
            .into_iter()
            .flat_map(|object| object.as_object().unwrap().clone())
            .collect();
            assert_eq!(
                room_status(fixture, compact, 1, None)?,
                Value::Object(expected),
                "{name} {mode}"
            );
        }
    }
    assert!(room.path().join("profile-custom.toml").is_file());
    for (id, status) in [("dead", "failed"), ("handoff", "done")] {
        let job: Value = serde_json::from_slice(&fs::read(jobs.join(format!("{id}.json")))?)?;
        assert_eq!(job["status"], status);
    }
    Ok(())
}

#[test]
fn startup_instructions_withhold_room_notes_until_trusted() {
    crate::with_test_home(
        "mcp::status_tests::startup_instructions_withhold_room_notes_until_trusted",
        |home| {
            let room = Room::init(home.join("room")).unwrap();
            const MARKER: &str = "ROOMIA-238-UNTRUSTED-MARKER";
            fs::write(room.path().join("board.md"), format!("# Board\n{MARKER}\n")).unwrap();
            fs::create_dir_all(room.path().join("agents")).unwrap();
            fs::write(room.path().join("agents/codex.md"), MARKER).unwrap();
            let text = startup_sections(&room).concat();
            assert!(!text.contains(MARKER), "{text}");
            assert!(text.contains(UNTRUSTED_ROOM), "{text}");
            assert!(text.contains("<roomia-leader-card>"), "{text}");
            trust::set(&room.workspace(), true).unwrap();
            let text = startup_sections(&room).concat();
            assert!(text.contains(MARKER), "{text}");
            assert!(!text.contains(UNTRUSTED_ROOM), "{text}");
            assert!(text.contains("<roomia-leader-card>"), "{text}");
        },
    );
}

#[test]
fn room_status_sections_jobs_omits_quotas_and_roles_and_keeps_alerts() {
    crate::with_test_home(
        "mcp::status_tests::room_status_sections_jobs_omits_quotas_and_roles_and_keeps_alerts",
        |home| {
            let room = Room::init(home.join("room")).unwrap();
            let config = home.join(".config/roomia");
            fs::create_dir_all(&config).unwrap();
            fs::write(config.join("budgets.toml"), "[codex]\nfive_hour_cap = 50\n").unwrap();
            let sessions = home.join(".codex/sessions");
            fs::create_dir_all(&sessions).unwrap();
            fs::write(
                sessions.join("rollout-quota.jsonl"),
                json!({"rate_limits": {
                    "primary": {"used_percent": 80},
                    "secondary": {"used_percent": 20}
                }})
                .to_string(),
            )
            .unwrap();

            let jobs = room.path().join("jobs");
            fs::create_dir_all(&jobs).unwrap();
            let started = Utc::now() - TimeDelta::minutes(5);
            let running = json!({
                "id": "working", "chair": 1, "agent": "codex", "status": "running",
                "started": started, "pid": u32::MAX - 1, "task": "Apply fix",
                "role_downgraded": "ran as junior without expected_shell",
            });
            fs::write(
                jobs.join("working.json"),
                serde_json::to_vec(&running).unwrap(),
            )
            .unwrap();
            let lock = fs::File::create(jobs.join("working.run")).unwrap();
            lock.lock_file().unwrap();

            let blocked = json!({
                "id": "blocked1", "chair": 2, "agent": "codex", "status": "blocked",
                "started": started, "finished": Utc::now(), "pid": u32::MAX - 1,
                "task": "Blocked task",
            });
            fs::write(
                jobs.join("blocked1.json"),
                serde_json::to_vec(&blocked).unwrap(),
            )
            .unwrap();

            let failed = json!({
                "id": "failed1", "chair": 3, "agent": "codex", "status": "failed",
                "started": started, "finished": Utc::now(), "pid": u32::MAX - 1,
                "task": "Failed task",
            });
            fs::write(
                jobs.join("failed1.json"),
                serde_json::to_vec(&failed).unwrap(),
            )
            .unwrap();

            let connection = Connection {
                called_agent: true,
                ..Connection::default()
            };
            let params = json!({"name": "room_status", "arguments": {"sections": ["jobs"]}});
            let status = call_tool(&room, &params, &connection, &|_| {}, "1", &mut None).unwrap();

            assert!(status.get("jobs").is_some(), "{status}");
            assert!(status.get("quotas").is_none(), "{status}");
            assert!(status.get("agents").is_none(), "{status}");
            assert!(status.get("chairs").is_none(), "{status}");
            assert!(status.get("unread_jobs").is_none(), "{status}");
            assert!(status.get("merge_queue").is_none(), "{status}");
            assert!(status.get("board").is_none(), "{status}");
            assert!(status.get("briefing").is_none(), "{status}");

            let cap_alerts = status["cap_alerts"].as_array().unwrap();
            assert!(
                cap_alerts
                    .iter()
                    .any(|alert| alert["account"] == "codex" && alert["kind"] == "refused_cap"),
                "{cap_alerts:?}"
            );
            let warnings: Vec<_> = status["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .filter_map(Value::as_str)
                .collect();
            assert!(
                warnings.iter().any(|w| w.contains("role downgraded")),
                "{warnings:?}"
            );
            assert!(
                warnings.iter().any(|w| w.contains("quota cap reached")),
                "{warnings:?}"
            );
            assert!(
                warnings
                    .iter()
                    .any(|w| w.contains("1 blocked job, 1 failed job")),
                "{warnings:?}"
            );

            let other_params = json!({
                "name": "room_status",
                "arguments": {"sections": ["chairs", "unread", "queue"]}
            });
            let other =
                call_tool(&room, &other_params, &connection, &|_| {}, "2", &mut None).unwrap();
            assert!(other.get("chairs").is_some(), "{other}");
            assert!(other.get("unread_jobs").is_some(), "{other}");
            assert!(other.get("merge_queue").is_some(), "{other}");
            assert!(other.get("jobs").is_none(), "{other}");
            assert!(other.get("quotas").is_none(), "{other}");
            assert!(other.get("agents").is_none(), "{other}");
        },
    );
}

#[test]
fn room_status_without_sections_matches_current_output() {
    crate::with_test_home(
        "mcp::status_tests::room_status_without_sections_matches_current_output",
        |home| {
            let room = Room::init(home.join("room")).unwrap();
            let connection = Connection {
                called_agent: true,
                ..Connection::default()
            };
            for compact in [false, true] {
                let params = json!({"name": "room_status", "arguments": {"compact": compact}});
                let via_tool =
                    call_tool(&room, &params, &connection, &|_| {}, "1", &mut None).unwrap();
                let direct = room_status(&room, compact, DEFAULT_MINUTES, None).unwrap();
                // Seconds to a quota reset count down between the two reads.
                assert_eq!(
                    without_countdowns(via_tool.clone()),
                    without_countdowns(direct)
                );
                assert!(via_tool.get("quotas").is_some());
                assert!(via_tool.get("agents").is_some());
                assert!(via_tool.get("cap_alerts").is_none());
            }
        },
    );
}

#[test]
fn room_status_unknown_section_errors() {
    crate::with_test_home(
        "mcp::status_tests::room_status_unknown_section_errors",
        |home| {
            let room = Room::init(home.join("room")).unwrap();
            let connection = Connection {
                called_agent: true,
                ..Connection::default()
            };
            let params = json!({"name": "room_status", "arguments": {"sections": ["bogus"]}});
            let err = call_tool(&room, &params, &connection, &|_| {}, "1", &mut None)
                .unwrap_err()
                .to_string();
            assert!(err.contains("bogus"), "{err}");
            for valid in ["jobs", "chairs", "unread", "queue"] {
                assert!(err.contains(valid), "{err}");
            }
        },
    );
}

fn without_countdowns(mut value: Value) -> Value {
    match &mut value {
        Value::Object(map) => {
            map.remove("resets_in");
            for item in map.values_mut() {
                *item = without_countdowns(item.take());
            }
        }
        Value::Array(items) => {
            for item in items {
                *item = without_countdowns(item.take());
            }
        }
        _ => {}
    }
    value
}
