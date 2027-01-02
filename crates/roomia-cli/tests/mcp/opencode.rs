use super::*;

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "roomia's own OpenCode runs need the sandbox"
)]
fn opencode_catalog_is_read_only_when_listed_or_named() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    fs::write(room.path().join("routing.toml"), "[codex]\n")?;
    write_fixture_script(
        &home.join("opencode"),
        r#"#!/bin/sh
if test "$1" = models; then : > "$HOME/.local/share/opencode/catalog-read"; fi
"#,
    )?;
    let marker = home.join(".local/share/opencode/catalog-read");
    let quota = |args: &[&str]| -> Result<()> {
        let output = cli(&room, home).arg("quota").args(args).output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    };
    quota(&[])?;
    assert!(!marker.exists());
    quota(&["opencode"])?;
    assert!(marker.exists());
    Ok(())
}

#[cfg(unix)]
#[test]
fn opencode_cached_catalog_reaches_agent_manual_and_call_menu_without_cli() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    trust_fixture(&room, home)?;
    fs::write(
        room.path().join("routing.toml"),
        "[opencode]\nsandbox = 'off'\n",
    )?;
    write_fixture_script(
        &home.join("opencode"),
        r#"#!/bin/sh
: > "$HOME/opencode-invoked"
exit 1
"#,
    )?;
    let cache = home.join("cache/roomia");
    fs::create_dir_all(&cache)?;
    let expected: Vec<String> = (1..=8).map(|n| format!("cheapllm/model-{n}")).collect();
    fs::write(
        cache.join("opencode-models.json"),
        serde_json::to_vec(&json!({
            "read_at": "2026-12-28T12:00:00Z",
            "models": expected,
            "disabled": ["paid/off"],
            "zero_cost": ["cheapllm/model-1"],
            "has_catalog_costs": true,
            "picker": {
                "read_at": "2026-12-28T12:00:00Z",
                "updated_at": "2026-12-28T12:00:00Z",
                "models": {
                    "entries": [
                        {
                            "id": "cheapllm/model-1",
                            "label": null,
                            "efforts": ["low", "high"],
                            "variants": [["low", "cheapllm/model-1#low"], ["high", "cheapllm/model-1#high"]],
                            "requires_variant": false,
                            "hidden": false
                        },
                        {
                            "id": "paid/off",
                            "label": null,
                            "efforts": ["high"],
                            "variants": [["high", "paid/off#high"]],
                            "requires_variant": false,
                            "hidden": true
                        }
                    ]
                },
                "failed": false,
                "error": null
            }
        }))?,
    )?;

    let menu_page = |id, page: usize| {
        tool(
            id,
            "call_agent",
            json!({
                "plan": "none",
                "reason": OUTSIDE_REASON,
                "agent": "opencode",
                "model": null,
                "task": "Format files",
                "menu_page": page,
            }),
        )
    };
    let replies = transcript(
        &room,
        home,
        &[
            tool(1, "agent_manual", json!({"agent": "opencode"})),
            menu_page(2, 1),
            tool(
                3,
                "call_agent",
                json!({
                    "plan": "none",
                    "reason": OUTSIDE_REASON,
                    "agent": "opencode",
                    "model": "cheapllm/model-1#high",
                    "model_reason": "Cached variant.",
                    "dry_run": true,
                    "task": "Format files",
                }),
            ),
            tool(
                4,
                "call_agent",
                json!({
                    "plan": "none",
                    "reason": OUTSIDE_REASON,
                    "agent": "opencode",
                    "model": "paid/off",
                    "model_reason": "Disabled model.",
                    "dry_run": true,
                    "task": "Format files",
                }),
            ),
            menu_page(5, 2),
        ],
        false,
    )?;

    let manual = data(&replies[0]);
    assert_eq!(manual["models"], json!(expected), "{manual}");
    assert_eq!(manual["models_total"], json!(8), "{manual}");

    let menu = data(&replies[1]);
    assert_eq!(menu["more"], "4 more rows: menu_page 2", "{menu}");
    let second = data(&replies[4]);
    let mut asks = Vec::new();
    let mut direct = Vec::new();
    for page in [&menu, &second] {
        for row in page["rows"].as_array().context("menu rows")? {
            assert_eq!(row["agent"], "opencode", "{row}");
            let model = row["model"].as_str().context("menu model")?;
            if row["ask"] == true {
                asks.push(model);
            } else {
                direct.push(model);
            }
        }
    }
    asks.sort_unstable();
    assert_eq!(asks, expected);
    assert_eq!(direct, ["cheapllm/model-1#high"]);

    let variant_preview = data(&replies[2]);
    assert_eq!(variant_preview["would_start"], true, "{variant_preview}");
    assert_eq!(
        variant_preview["contract"]["models_source"], "catalog",
        "{variant_preview}"
    );

    let disabled_preview = data(&replies[3]);
    assert_eq!(disabled_preview["would_start"], false, "{disabled_preview}");
    assert!(
        disabled_preview["refusals"]
            .to_string()
            .contains("unsupported model"),
        "{disabled_preview}"
    );

    assert!(
        !home.join("opencode-invoked").exists(),
        "cached catalog lookup must not invoke opencode"
    );
    Ok(())
}

#[cfg(unix)]
#[test]
#[cfg_attr(
    not(target_os = "linux"),
    ignore = "the role sandbox is Linux-only (bubblewrap) for now"
)]
fn opencode_free_limit_falls_back_and_learns_from_stats() -> Result<()> {
    skip_without_nested_bwrap!();
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    trust_fixture(&room, home)?;
    fs::write(
        room.path().join("routing.toml"),
        "[opencode]\nweight = 10\nsandbox = 'off'\n[codex]\nweight = 1\n",
    )?;
    let opencode = home.join("opencode");
    fs::write(
        &opencode,
        r#"#!/bin/sh
if test "$1" = stats; then
    test "$2" = --json && test "$3" = --days && test "$4" -ge 1 || exit 10
    /bin/cat "$HOME/stats.json"
    exit
fi
printf 'run\n' >> "$HOME/opencode-runs"
case "$*" in
  *partial*) /bin/cp "$HOME/hit-stats.json" "$HOME/stats.json"; printf '%s\n' '{"type":"tool_use","sessionID":"open","part":{"tool":"fixture"}}' ;;
esac
printf '%s\n' '{"type":"error","sessionID":"open","error":{"type":"provider.free-limit","status":429,"retryAfterMs":13250000}}'
"#,
    )?;
    roomia_core::make_test_program(opencode)?;
    let codex = home.join("codex");
    fs::write(
        &codex,
        r#"#!/bin/sh
printf 'run\n' >> "$HOME/codex-runs"
printf '%s\n' '{"type":"thread.started","thread_id":"fallback"}' '{"type":"item.completed","item":{"type":"agent_message","text":"fallback completed"}}'
"#,
    )?;
    roomia_core::make_test_program(codex)?;
    let stats = |input| {
        fs::write(
            home.join("stats.json"),
            json!({
                "tokens": {"input": input, "output": 75, "reasoning": 25}
            })
            .to_string(),
        )
    };
    stats(900)?;

    let output = cli(&room, home)
        .args(UNNAMED_CALL)
        .args(["--model=opencode/iceman-free", "--model-reason=Fixture."])
        .args(["auto", "format this"])
        .output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8(output.stdout)?.contains("fallback completed"));
    let jobs = roomia_core::jobs::Jobs::new(&room);
    let list = jobs.status(None)?;
    let completed = &list["jobs"][0];
    assert_eq!(completed["status"], "done");
    assert_eq!(completed["agent"], "codex");
    assert_eq!(completed["limit_hit"], true);

    let quota = |expected: &str| -> Result<()> {
        let result = cli(&room, home).args(["quota", "opencode"]).output()?;
        assert!(result.status.success());
        let result = String::from_utf8(result.stdout)?;
        assert!(result.contains(expected), "{result}");
        Ok(())
    };
    quota("limited until")?;
    let route = |agent: &str| -> Result<()> {
        let output = cli(&room, home).args(["route", "format this"]).output()?;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(String::from_utf8(output.stdout)?.starts_with(agent));
        Ok(())
    };
    route("codex:")?;

    let cache_path = home.join("cache/roomia/opencode-quota.json");
    let expire = || -> Result<()> {
        let mut cache: Value = serde_json::from_slice(&fs::read(&cache_path)?)?;
        cache["limited_until"] = json!(Utc::now() - Duration::minutes(1));
        fs::write(&cache_path, cache.to_string())?;
        Ok(())
    };
    expire()?;
    stats(1350)?;
    quota("~45% (estimate)")?;
    route("opencode:")?;

    fs::write(
        home.join("hit-stats.json"),
        json!({
            "tokens": {"input": 2100, "output": 75, "reasoning": 25}
        })
        .to_string(),
    )?;
    let output = cli(&room, home)
        .args(UNNAMED_CALL)
        .args(["--model=opencode/iceman-free", "--model-reason=Fixture."])
        .args(["auto", "format partial task"])
        .output()?;
    assert!(!output.status.success());
    let limit = jobs.status(None)?["jobs"][0].clone();
    assert_eq!(limit["status"], "limit_hit");
    assert_eq!(limit["limit_hit"], true);
    assert_eq!(
        fs::read_to_string(home.join("codex-runs"))?.lines().count(),
        1
    );

    expire()?;
    stats(2650)?;
    quota("~50% (estimate)")?;
    route("opencode:")?;
    stats(3150)?;
    quota("~95% (estimate)")?;
    route("codex:")?;
    let mut cache: Value = serde_json::from_slice(&fs::read(&cache_path)?)?;
    cache["limited_until"] = json!(Utc::now() - Duration::days(2));
    fs::write(&cache_path, cache.to_string())?;
    quota("window may have reset")?;
    route("opencode:")?;

    let reply = transcript(
        &room,
        home,
        &[tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"auto", "task":"format this"}),
        )],
        false,
    )?;
    let reply = data(&reply[0]);
    assert_eq!(reply["agent"], "codex");
    assert_eq!(reply["limit_hit"], true);
    Ok(())
}

#[test]
fn opencode_limit_error_leads_the_failure_and_a_known_limit_refuses_the_next_call() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    trust_fixture(&room, home)?;
    fs::write(
        room.path().join("routing.toml"),
        "[opencode]\nsandbox = 'off'\n",
    )?;
    let opencode = home.join("opencode");
    fs::write(
        &opencode,
        r#"#!/bin/sh
if test "$1" = stats; then
    printf '%s\n' '{"tokens":{"input":900,"output":75,"reasoning":25}}'
    exit
fi
printf 'run\n' >> "$HOME/opencode-runs"
printf '%s\n' '{"type":"tool_use","sessionID":"open","part":{"tool":"fixture"}}' '{"type":"step_finish","sessionID":"open","part":{"tokens":{"input":400000,"output":10,"reasoning":0,"cache":{"read":0,"write":0}}}}' '{"type":"error","sessionID":"open","error":{"type":"provider.free-limit","status":429,"retryAfterMs":13250000}}'
"#,
    )?;
    roomia_core::make_test_program(opencode)?;

    let output = cli(&room, home)
        .args(UNNAMED_CALL)
        .args(["--model=opencode/iceman-free", "--model-reason=Fixture."])
        .args(["opencode", "format this"])
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    let failure = stderr
        .lines()
        .find_map(|line| line.strip_prefix("Error: "))
        .unwrap_or(&stderr)
        .trim_start();
    assert!(
        failure.starts_with("OpenCode free usage limit reached (limited until "),
        "{stderr}"
    );
    assert!(
        stderr.contains("token warning threshold exceeded"),
        "{stderr}"
    );

    // A CLI call also refuses a known limit before creating a job.
    let output = cli(&room, home)
        .args(UNNAMED_CALL)
        .args(["--model=opencode/iceman-free", "--model-reason=Fixture."])
        .args(["opencode", "review this"])
        .output()?;
    assert!(!output.status.success());
    let stderr = String::from_utf8(output.stderr)?;
    assert!(stderr.contains("quota is limited until"), "{stderr}");
    assert_eq!(
        fs::read_to_string(home.join("opencode-runs"))?
            .lines()
            .count(),
        1
    );

    // The limit is now known: the next call is refused before anything is dispatched.
    let reply = transcript(
        &room,
        home,
        &[tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"opencode", "task":"review this"}),
        )],
        false,
    )?;
    assert_eq!(reply[0]["result"]["isError"], true);
    assert!(content(&reply[0]).contains("quota is limited until"));
    assert_eq!(
        fs::read_to_string(home.join("opencode-runs"))?
            .lines()
            .count(),
        1
    );
    Ok(())
}

#[test]
fn opencode_free_window_does_not_block_another_providers_model() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    trust_fixture(&room, home)?;
    fs::write(
        room.path().join("routing.toml"),
        "[opencode]\nsandbox = 'off'\n",
    )?;
    // The account's own free window is spent; the call's model is another provider's.
    fs::create_dir_all(home.join("cache/roomia"))?;
    fs::write(
        home.join("cache/roomia/opencode-quota.json"),
        json!({
            "hit_at": Utc::now(),
            "limited_until": Utc::now() + Duration::hours(2)
        })
        .to_string(),
    )?;
    let opencode = home.join("opencode");
    fs::write(
        &opencode,
        r#"#!/bin/sh
test "$1" = run || exit 1
model=
while test "$#" -gt 0; do
    test "$1" = --model && model=$2
    shift
done
printf '%s\n' "$model" >> "$HOME/opencode-called"
printf '%s\n' '{"type":"text","sessionID":"s","part":{"text":"done"}}'
"#,
    )?;
    roomia_core::make_test_program(&opencode)?;

    let reply = transcript(
        &room,
        home,
        &[tool(
            1,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"opencode","model":"nvidia/moonshotai/kimi-k3.1-pro","model_reason":"Fixture.","task":"Format files"}),
        )],
        false,
    )?;
    let reply = data(&reply[0]);
    assert_eq!(reply["model"], "nvidia/moonshotai/kimi-k3.1-pro", "{reply}");
    assert_eq!(
        fs::read_to_string(home.join("opencode-called"))?,
        "nvidia/moonshotai/kimi-k3.1-pro\n"
    );

    // The provider's own limit still refuses the call, and the refusal names it.
    fs::write(
        home.join("cache/roomia/opencode-provider-nvidia.json"),
        json!({
            "limited_at": Utc::now(),
            "until": Utc::now() + Duration::hours(2)
        })
        .to_string(),
    )?;
    let refused = transcript(
        &room,
        home,
        &[tool(
            2,
            "call_agent",
            json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"opencode","model":"nvidia/moonshotai/kimi-k3.1-pro","model_reason":"Fixture.","task":"Format files"}),
        )],
        false,
    )?;
    let text = content(&refused[0]);
    assert_eq!(refused[0]["result"]["isError"], true, "{text}");
    assert!(
        text.contains("nvidia") && text.contains("quota is limited until"),
        "{text}"
    );
    Ok(())
}
