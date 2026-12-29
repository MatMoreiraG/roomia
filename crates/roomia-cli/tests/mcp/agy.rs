use super::*;

#[test]
fn agy_quota_uses_supported_probe_and_routing_uses_the_cache() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    let agy = home.join("agy");
    let reset = (Utc::now() + Duration::days(3)).to_rfc3339();
    fs::write(home.join("agy-reset"), format!("{reset}\n"))?;
    fs::write(
        &agy,
        r#"#!/bin/sh
printf '%s\n' "$#" "$@" > "$HOME/agy-args"
test "$#" -eq 4 && test "$1" = -p && test "$3" = --effort && test "$4" = low || exit 11
case "$2" in
    *'swarm tool with action "models"'*) ;;
    *) exit 12 ;;
esac
printf 'probe\n' >> "$HOME/agy-probes"
IFS= read -r reset < "$HOME/agy-reset" || exit 13
printf '{"quotas":{"claude-pro":{"quota_remaining":"94%%","quota_resets":"%s"}}}\n' "$reset"
"#,
    )?;
    roomia_core::make_test_program(agy)?;
    let route = || {
        cli(&room, home)
            .args(["route", "--tier", "heavy", "review this"])
            .output()
    };
    assert!(route()?.status.success());
    assert!(!home.join("agy-probes").exists());
    for _ in 0..2 {
        let output = cli(&room, home).args(["quota", "agy"]).output()?;
        let stdout = String::from_utf8(output.stdout)?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        let args = fs::read_to_string(home.join("agy-args")).unwrap_or_default();
        assert!(output.status.success(), "{stdout}{stderr}{args}");
        assert!(
            stdout.contains("6% (read "),
            "{stdout}{stderr}\nargs: {args}"
        );
    }
    assert!(route()?.status.success());
    assert_eq!(fs::read_to_string(home.join("agy-probes"))?, "probe\n");
    Ok(())
}

#[test]
fn agy_quota_reads_both_windows_from_usage_and_never_runs_the_model_probe() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    let agy = home.join("agy");
    let five = (Utc::now() + Duration::hours(3)).to_rfc3339();
    let week = (Utc::now() + Duration::days(5)).to_rfc3339();
    fs::write(
        home.join("agy-usage"),
        format!(
            "Gemini Models\tWeekly Limit Remaining\t95%\t{week}\nGemini Models\tFive Hour Limit Remaining\t86%\t{five}\nClaude and GPT models\tWeekly Limit Remaining\t100%\t1970-01-01T00:00:00Z\nClaude and GPT models\tFive Hour Limit Remaining\t100%\t1970-01-01T00:00:00Z\n"
        ),
    )?;
    fs::write(
        &agy,
        r#"#!/bin/sh
test "$#" -eq 2 && test "$1" = -p && test "$2" = /usage || exit 11
printf 'usage\n' >> "$HOME/agy-calls"
while IFS= read -r line; do printf '%s\n' "$line"; done < "$HOME/agy-usage"
"#,
    )?;
    roomia_core::make_test_program(&agy)?;

    let output = cli(&room, home).args(["quota", "agy"]).output()?;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("5 h Claude 0% (read "), "{stdout}");
    assert!(stdout.contains("Weekly Claude 0% (read "), "{stdout}");
    assert!(stdout.contains("5 h Gemini 16% (read "), "{stdout}");
    assert!(stdout.contains("Weekly Gemini 5% (read "), "{stdout}");
    Ok(())
}

#[test]
fn agy_paid_plan_reads_per_family_windows_forces_refresh_and_routes_by_model() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    let agy = home.join("agy");
    let claude_reset = (Utc::now() + Duration::hours(5)).to_rfc3339();
    let gemini_reset = (Utc::now() + Duration::hours(4) + Duration::minutes(58)).to_rfc3339();
    let week = (Utc::now() + Duration::days(5)).to_rfc3339();
    // Gemini only ever comes from `/usage`; the model probe never supplies it.
    fs::write(
        home.join("agy-usage"),
        format!(
            "Claude and GPT models\tFive Hour Limit Remaining\t92%\t{claude_reset}\nClaude and GPT models\tWeekly Limit Remaining\t92%\t{week}\nGemini Models\tFive Hour Limit Remaining\t99%\t{gemini_reset}\nGemini Models\tWeekly Limit Remaining\t99%\t{week}\n"
        ),
    )?;
    fs::write(
        &agy,
        r#"#!/bin/sh
test "$#" -eq 2 && test "$1" = -p && test "$2" = /usage || exit 11
printf 'usage\n' >> "$HOME/agy-probes"
while IFS= read -r line; do printf '%s\n' "$line"; done < "$HOME/agy-usage"
"#,
    )?;
    roomia_core::make_test_program(&agy)?;

    let output = cli(&room, home).args(["quota", "agy"]).output()?;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.contains("5 h Claude 10% (read "), "{stdout}");
    assert!(stdout.contains("5 h Gemini 3% (read "), "{stdout}");

    // Within 1 h, a normal quota query uses the cache; --refresh --force forces a second read.
    let output = cli(&room, home).args(["quota", "agy"]).output()?;
    assert!(output.status.success());
    assert_eq!(fs::read_to_string(home.join("agy-probes"))?, "usage\n");

    let output = cli(&room, home)
        .args(["quota", "agy", "--refresh", "--force"])
        .output()?;
    assert!(output.status.success());
    assert_eq!(
        fs::read_to_string(home.join("agy-probes"))?,
        "usage\nusage\n"
    );

    fs::write(home.join("codex"), "#!/bin/sh\nexit 0\n")?;
    roomia_core::make_test_program(home.join("codex"))?;

    // With weekly cap = 5 on agy and no model, the tightest window, Claude (10% used), refuses.
    fs::write(
        room.path().join("routing.toml"),
        "[agy]\nweight = 10\nlimits = { weekly = 5 }\n[codex]\nweight = 1\n",
    )?;
    let output = cli(&room, home)
        .args(["route", "--tier", "heavy", "review this"])
        .output()?;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout)?;
    assert!(stdout.starts_with("codex:"), "{stdout}");
    Ok(())
}

/// With the Claude weekly window spent and the Gemini windows free, an agy call is checked
/// against the window of the model it will use: the given one, else the tightest window.
#[test]
fn agy_call_is_checked_against_the_window_of_the_model_it_will_use() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    let agy = home.join("agy");
    let five = (Utc::now() + Duration::hours(4)).to_rfc3339();
    let week = (Utc::now() + Duration::days(5)).to_rfc3339();
    fs::write(
        home.join("agy-usage"),
        format!(
            "Claude and GPT models\tFive Hour Limit Remaining\t90%\t{five}\nClaude and GPT models\tWeekly Limit Remaining\t0%\t{week}\nGemini Models\tFive Hour Limit Remaining\t95%\t{five}\nGemini Models\tWeekly Limit Remaining\t95%\t{week}\n"
        ),
    )?;
    fs::write(
        &agy,
        "#!/bin/sh\nwhile IFS= read -r line; do printf '%s\\n' \"$line\"; done < \"$HOME/agy-usage\"\n",
    )?;
    roomia_core::make_test_program(&agy)?;
    fs::write(room.path().join("routing.toml"), "[agy]\nweight = 1\n")?;
    // Read the windows once so the cache holds them.
    let output = cli(&room, home).args(["quota", "agy"]).output()?;
    assert!(output.status.success());
    // A called agent's call, which gets no menu when it names no model.
    let dry = |extra: Value| -> Result<Value> {
        let mut args = json!({"plan":"none","reason":OUTSIDE_REASON,"agent":"agy","task":"Fix the parser","dry_run":true,"model":null});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        Ok(data(
            &called_transcript(&room, home, &[tool(1, "call_agent", args)])?.remove(0),
        ))
    };
    let quota_refusals = |reply: &Value| -> Vec<String> {
        reply["refusals"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|refusal| refusal.as_str())
            .filter(|refusal| refusal.contains("quota"))
            .map(str::to_owned)
            .collect()
    };

    // A Gemini model: the Gemini windows decide.
    let reply = dry(json!({"model":"gemini-4-hydrogen-high","model_reason":"fixture"}))?;
    assert_eq!(quota_refusals(&reply), Vec::<String>::new(), "{reply}");
    assert_eq!(reply["would_start"], true, "{reply}");

    // An explicit Claude model is still refused for the spent Claude window.
    let reply = dry(json!({"model":"claude-opus-5-5-high","model_reason":"fixture"}))?;
    assert_eq!(reply["would_start"], false, "{reply}");
    assert!(!quota_refusals(&reply).is_empty(), "{reply}");

    // No model: the tightest window decides.
    let reply = dry(json!({}))?;
    assert_eq!(reply["would_start"], false, "{reply}");
    assert!(!quota_refusals(&reply).is_empty(), "{reply}");
    Ok(())
}
