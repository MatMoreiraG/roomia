use super::*;

const FLASH: &str = "opencode/deepseek-v4.1-flash-free";
const HYDROGEN: &str = "gemini-4-hydrogen-low";

struct Fixture {
    dir: FixtureDir,
    room: Room,
}

impl Fixture {
    fn new() -> Result<Self> {
        let dir = fixture_dir()?;
        let room = Room::init(dir.path().join("room"))?;
        trust_fixture(&room, dir.path())?;
        // Cursor and Devin need senior, and no agent is senior by default.
        raise_to_senior(&room, "cursor")?;
        raise_to_senior(&room, "devin")?;
        Ok(Self { dir, room })
    }

    fn routing(&self, text: &str) -> Result<()> {
        fs::write(self.room.path().join("routing.toml"), text)?;
        Ok(())
    }

    fn call(&self, agent: &str, role: &str, extra: Value) -> Result<Value> {
        let mut args = json!({"agent":agent, "role":role, "read_only":true,
                "task":"reply ok", "plan":"none", "reason":OUTSIDE_REASON, "report":false,
                "model_reason":"Fixture."});
        args.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        Ok(transcript(
            &self.room,
            self.dir.path(),
            &[tool(1, "call_agent", args)],
            false,
        )?
        .remove(0))
    }

    fn preview(&self, agent: &str, role: &str, mut extra: Value) -> Result<Value> {
        extra["dry_run"] = true.into();
        extra["role_reason"] = "Fixture preview needs this role.".into();
        Ok(data(&self.call(agent, role, extra)?))
    }
}

#[test]
fn preview_senior_without_expected_shell() -> Result<()> {
    let f = Fixture::new()?;
    for program in ["codex", "agent"] {
        write_fixture_script(&f.dir.path().join(program), "#!/bin/sh\nexit 0\n")?;
    }
    let model = json!({"model":"gpt-6-astra", "shell_free": null});
    let dry = f.preview("codex", "senior", model.clone())?;
    let reason = dry["role_downgraded"].as_str().unwrap();
    assert!(reason.starts_with("Runs as junior"), "{dry}");
    assert_eq!(dry["role_check"], reason, "{dry}");
    assert_eq!(dry["attempts"][0]["role"], "junior", "{dry}");
    assert_eq!(dry["contract"]["shell"], false, "{dry}");

    let mut listed = model.clone();
    listed["expected_shell"] = json!(["cargo fmt*"]);
    let dry = f.preview("codex", "senior", listed)?;
    assert_eq!(dry["role_check"], "accepted", "{dry}");
    assert_eq!(dry["attempts"][0]["role"], "senior", "{dry}");
    assert!(dry.get("role_downgraded").is_none(), "{dry}");

    let dry = f.preview(
        "cursor",
        "senior",
        json!({"model":"composer-2.5", "shell_free": null}),
    )?;
    assert_eq!(dry["role_check"], "accepted", "{dry}");
    assert_eq!(dry["attempts"][0]["role"], "senior", "{dry}");
    assert!(
        dry["shell_undeclared"]
            .as_str()
            .is_some_and(|note| note.contains("cannot run as junior")),
        "{dry}"
    );
    Ok(())
}

#[test]
fn preview_roles_and_effort() -> Result<()> {
    let f = Fixture::new()?;
    for program in [
        "codex",
        "claude",
        "agy",
        "opencode",
        "copilot",
        "agent",
        "devin",
        "llm-local",
    ] {
        write_fixture_script(&f.dir.path().join(program), "#!/bin/sh\nexit 0\n")?;
    }
    for (agent, model, effort) in [
        ("codex", "gpt-6-astra", "low"),
        ("claude", "haiku", "low"),
        ("agy", HYDROGEN, "medium"),
        ("opencode", FLASH, "low"),
        ("copilot", "auto", "low"),
        ("cursor", "composer-2.5", "low"),
        ("devin", "swe-2-flash", "low"),
        ("local", "local/local", "low"),
    ] {
        for role in ["intern", "junior", "senior"] {
            let dry = f.preview(agent, role, json!({"model":model, "effort":effort}))?;
            let refusal = match (agent, role) {
                ("agy", "junior") | ("local", "junior" | "senior") => {
                    Some(format!("{agent} cannot run as {role}"))
                }
                ("cursor" | "devin", "intern" | "junior") => {
                    Some(format!("{agent}: the {role} role has no shell."))
                }
                _ => None,
            };
            if let Some(reason) = refusal {
                let check = dry["role_check"].as_str().unwrap();
                assert!(check.starts_with(&reason), "{dry}");
                assert!(
                    dry["refusals"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|r| r.as_str().unwrap().contains(check)),
                    "{dry}"
                );
                assert_eq!(dry["asks"], json!([]), "{dry}");
                assert_eq!(dry["would_start"], false, "{dry}");
                continue;
            }
            assert_eq!(dry["role_check"], "accepted", "{dry}");
            assert_eq!(dry["would_start"], true, "{dry}");
            let contract = &dry["contract"];
            assert_eq!(contract["edits"], "read_only", "{dry}");
            assert_eq!(contract["shell"], role == "senior", "{dry}");
            assert_eq!(contract["session_continue"], role != "intern", "{dry}");
            if agent == "codex" {
                assert_eq!(contract["shell_enforced_off"], role != "senior", "{dry}");
            } else {
                assert!(contract.get("shell_enforced_off").is_none(), "{dry}");
            }
            assert_eq!(contract["model"], model, "{dry}");
            if matches!(agent, "codex" | "claude") {
                assert_eq!(contract["effort"], effort, "{dry}");
            } else {
                assert!(contract["effort"].is_null(), "{dry}");
                let warning = format!(
                    "{agent}: ignored effort {effort}. This model has no separate effort setting."
                );
                assert!(
                    dry["warnings"]
                        .as_array()
                        .unwrap()
                        .contains(&json!(warning)),
                    "{dry}"
                );
            }
            if role == "senior" && matches!(agent, "agy" | "opencode" | "copilot") {
                assert!(!dry["asks"].as_array().unwrap().is_empty(), "{dry}");
            }
        }
    }
    assert_eq!(job_records(&f.room)?, 0);
    assert!(f.room.cost_history()?.is_empty());
    Ok(())
}

#[test]
fn preview_role_with_quota() -> Result<()> {
    let f = Fixture::new()?;
    let cache = f.dir.path().join("cache/roomia");
    fs::create_dir_all(&cache)?;
    f.routing("[claude]\nlimits = { weekly = 90 }\nmodels = ['haiku']\n[codex]\nlimits = { five_hour = 50 }\n")?;
    write_codex_quota(f.dir.path(), 50)?;
    let dry = f.preview(
        "codex",
        "junior",
        json!({"model":"gpt-6-astra", "effort":"low"}),
    )?;
    assert_eq!(dry["role_check"], "accepted");
    assert_eq!(dry["contract"]["shell_enforced_off"], true);
    assert!(dry["refusals"].to_string().contains("quota cap"), "{dry}");
    write_codex_quota(f.dir.path(), 100)?;
    let full = f.preview("codex", "intern", json!({"effort":"high"}))?;
    for reason in ["quota cap", "reset time", "unsupported effort"] {
        assert!(full["refusals"].to_string().contains(reason), "{full}");
    }
    for (age, message) in [(0, "quota cap"), (48, "cannot verify cap 90")] {
        fs::write(cache.join("claude-rate.json"), json!({
                "type":"rate_limit_event", "written_at": Utc::now() - Duration::hours(age),
                "rate_limit_info":{"rateLimitType":"seven_day", "utilization":if age == 0 { 0.96 } else { 0.10 },
                                   "resetsAt":(Utc::now() + Duration::days(2)).timestamp()}
            }).to_string())?;
        for role in ["intern", "junior", "senior"] {
            let dry = f.preview("claude", role, json!({"model":"haiku","effort":"low"}))?;
            assert_eq!(dry["role_check"], "accepted", "{dry}");
            assert_eq!(dry["contract"]["shell"], role == "senior");
            assert_eq!(dry["would_start"], false);
            assert!(dry["refusals"].to_string().contains(message), "{dry}");
        }
    }
    fs::write(f.room.path().join("room.toml"), "[roles]\nsenior = false\n")?;
    let dry = f.preview("claude", "senior", json!({"model":"other"}))?;
    assert!(
        dry["role_check"]
            .as_str()
            .unwrap()
            .contains("this role is disabled"),
        "{dry}"
    );
    for reason in [
        "this role is disabled",
        "unsupported model",
        "cannot verify cap 90",
        "not found on PATH",
    ] {
        assert!(dry["refusals"].to_string().contains(reason), "{dry}");
    }
    assert_eq!(job_records(&f.room)?, 0);
    Ok(())
}

#[test]
fn preview_plan_limits() -> Result<()> {
    let f = Fixture::new()?;
    for program in ["opencode", "copilot"] {
        write_fixture_script(&f.dir.path().join(program), "#!/bin/sh\nexit 1\n")?;
    }
    let config = f.dir.path().join(".config/roomia");
    fs::create_dir_all(&config)?;
    fs::write(
        config.join("settings.json"),
        json!({"plan_labels":{
            "codex":"Free","claude":"Free","agy":"Free"
        }})
        .to_string(),
    )?;
    for (agent, role, model) in [
        ("codex", "senior", "gpt-6-ultrafast"),
        ("claude", "junior", "claude-fable-5-2"),
        ("agy", "intern", "gemini-4-neon-low"),
        ("opencode", "junior", "opencode/kimi-k3.1-pro#low"),
        ("copilot", "junior", "gpt-5"),
        ("cursor", "senior", "auto"),
    ] {
        let dry = f.preview(agent, role, json!({"model":model}))?;
        let text = dry["refusals"].to_string();
        assert!(
            text.contains(&format!("model {model} is not available on its Free plan.")),
            "{dry}"
        );
        if agent == "copilot" {
            assert!(
                text.contains("Retry with model: auto and omit effort."),
                "{dry}"
            );
        }
    }
    fs::write(
        config.join("settings.json"),
        r#"{"plan_labels":{"copilot":"Pro"}}"#,
    )?;
    let paid = f.preview("copilot", "junior", json!({"model":"gpt-5","effort":"max"}))?;
    assert_eq!(paid["would_start"], true, "{paid}");
    assert_eq!(paid["contract"]["effort"], "max", "{paid}");
    let variant = format!("{FLASH}#low");
    f.routing(&format!("[opencode]\nmodels = ['{variant}']\n"))?;
    let dry = f.preview(
        "opencode",
        "junior",
        json!({"model":variant,"effort":"high"}),
    )?;
    assert_eq!(dry["would_start"], true, "{dry}");
    assert_eq!(dry["contract"]["model"], variant, "{dry}");
    assert!(
        dry["warnings"].to_string().contains("ignored effort high"),
        "{dry}"
    );
    f.routing(&format!("[opencode]\nmodels = ['{FLASH}']\n"))?;
    let dry = f.preview(
        "opencode",
        "junior",
        json!({"model":"opencode/big-pickle","allow_unknown_model":true,"effort":"typo"}),
    )?;
    for message in ["unsupported model", "unsupported effort"] {
        assert!(dry["refusals"].to_string().contains(message), "{dry}");
    }
    Ok(())
}

#[test]
fn preview_defaults() -> Result<()> {
    let f = Fixture::new()?;
    let dry = f.preview("codex", "junior", json!({"read_only":false}))?;
    assert_eq!(dry["contract"]["role"], "junior", "{dry}");
    assert_eq!(dry["contract"]["model"], "fixture", "{dry}");
    assert!(dry["contract"]["effort"].is_null(), "{dry}");
    let review = f.preview(
        "claude",
        "junior",
        json!({"model":"haiku","effort":"low","kind":"review","read_only":false}),
    )?;
    assert_eq!(review["contract"]["edits"], "read_only", "{review}");
    let agy = f.preview("agy", "intern", json!({"effort":"low"}))?;
    assert_eq!(agy["contract"]["effort"], "low", "{agy}");
    assert_eq!(agy["contract"]["idle_timeout_secs"], 600);
    assert_eq!(agy["contract"]["hard_timeout_secs"], 900);
    let dropped = f.preview(
        "agy",
        "intern",
        json!({"model":"gemini-pro-orchestrator","effort":"low"}),
    )?;
    assert!(
        dropped["warnings"]
            .to_string()
            .contains("ignored effort low"),
        "{dropped}"
    );
    f.routing("[opencode]\neffort = 'high'\n[copilot]\neffort = 'high'\n")?;
    let silent = f.preview("opencode", "junior", json!({"model":FLASH,"timeout":"2s"}))?;
    assert_eq!(silent["contract"]["model"], FLASH, "{silent}");
    assert!(silent["contract"]["effort"].is_null());
    assert!(!silent["warnings"].to_string().contains("ignored effort"));
    assert_eq!(silent["contract"]["idle_timeout_secs"], 2);
    assert_eq!(silent["contract"]["hard_timeout_secs"], 3600);
    let auto = f.preview("copilot", "junior", json!({"model":"auto","effort":"low"}))?;
    assert!(
        auto["warnings"].to_string().contains("ignored effort low"),
        "{auto}"
    );
    assert_eq!(auto["asks"], json!([]));
    Ok(())
}

#[test]
fn preview_isolation() -> Result<()> {
    let f = Fixture::new()?;
    fs::write(
        f.room.path().join("room.toml"),
        "[sandbox]\nhome = 'real'\n",
    )?;
    f.routing("[agy]\nrole = 'senior'\n[codex]\nargs = ['--enable','shell_tool']\n")?;
    for (agent, role, args, message) in [
        (
            "agy",
            "senior",
            json!({"model":HYDROGEN}),
            "hide-secrets or private",
        ),
        (
            "agy",
            "junior",
            json!({"model":HYDROGEN}),
            "agy cannot run as junior",
        ),
        (
            "local",
            "intern",
            json!({"continue":true}),
            "intern role does not allow session continuation",
        ),
        ("local", "intern", json!({}), "local model unavailable now"),
        (
            "codex",
            "junior",
            json!({}),
            "remove --enable shell_tool from routing args",
        ),
    ] {
        let dry = f.preview(agent, role, args)?;
        assert!(dry["refusals"].to_string().contains(message), "{dry}");
        assert_eq!(dry["asks"], json!([]), "{dry}");
    }
    f.routing("[codex]\nsandbox = 'off'\nargs = ['-a','never']\n")?;
    let dry = f.preview("codex", "senior", json!({"read_only":false}))?;
    assert!(
        dry["refusals"]
            .to_string()
            .contains("approval policy override needs an enforced sandbox"),
        "{dry}"
    );
    assert_eq!(job_records(&f.room)?, 0);
    Ok(())
}

// Probes for login, catalog and quota are separate from delegated invocations.
// Never let a probe emit the test turn or wait on a synchronization file.
impl Fixture {
    fn install(&self, program: &str, body: &str) -> Result<()> {
        let script = format!(
            r#"#!/bin/sh
set -eu
case "${{1:-}}" in
    auth|status) exit 0 ;;
    run) ;;
    -p) if [ "$2" = /usage ]; then
            printf 'Gemini Models\tWeekly Limit Remaining\t100%%\t1970-01-01T00:00:00Z\nGemini Models\tFive Hour Limit Remaining\t100%%\t1970-01-01T00:00:00Z\n'
            exit 0
        fi ;;
    *) case "$*" in *"--output-format stream-json -p "*) ;; *) exit 1 ;; esac ;;
esac
{body}
"#
        );
        write_fixture_script(&self.dir.path().join(program), &script)
    }

    fn start(&self, agent: &str, mut args: Value) -> Result<String> {
        let (role, model) = match agent {
            "agy" => ("intern", HYDROGEN),
            "devin" => ("senior", "swe-2-flash"),
            "cursor" => ("senior", "composer-2.5"),
            "copilot" => ("junior", "auto"),
            "opencode" => ("junior", FLASH),
            _ => unreachable!(),
        };
        args["model"] = model.into();
        args["background"] = true.into();
        let started = data(&self.call(agent, role, args)?);
        Ok(started["id"].as_str().context("no job id")?.into())
    }

    fn run(&self, agent: &str, args: Value, expected: &str) -> Result<Value> {
        let id = self.start(agent, args)?;
        let job = wait_until_settled(&self.room, &id)?;
        assert_eq!(job["status"], expected, "{job}");
        Ok(job)
    }

    fn usage(&self, job: &Value, expected: [u64; 3]) -> Result<()> {
        let costs = self.room.cost_history()?;
        let entries: Vec<_> = costs
            .iter()
            .filter(|entry| entry.job.as_deref() == job["id"].as_str())
            .collect();
        assert_eq!(entries.len(), 1, "{job}");
        let entry = entries[0];
        assert_eq!(
            [entry.input_tokens, entry.cached_tokens, entry.output_tokens],
            expected
        );
        Ok(())
    }
}

const STEP: &str = r#"echo '{"type":"text","sessionID":"ses_1","part":{"type":"text","text":"ok"}}'
echo '{"type":"step_finish","sessionID":"ses_1","part":{"tokens":{"input":10,"output":2,"reasoning":1,"cache":{"read":3,"write":0}}}}'"#;

#[test]
fn opencode_resume() -> Result<()> {
    let f = Fixture::new()?;
    let bind = |account: &str| -> Result<()> {
        fs::create_dir(f.dir.path().join(account))?;
        f.routing(&format!(
            "[reviewer]\nadapter = 'opencode'\nconfig_dir = '~/{account}'\n"
        ))
    };
    bind("first")?;
    f.install(
        "opencode",
        &format!(
            r#"case "$*" in
    *"--session ses_1 "*) test -f "$HOME/resume" ;;
    *"--session "*) exit 2 ;;
    *) test ! -f "$HOME/resume" ;;
esac
{STEP}"#
        ),
    )?;
    let mut ids = Vec::new();
    for resume in [false, true] {
        if resume {
            fs::write(f.dir.path().join("resume"), "")?;
        }
        let reply = data(&f.call(
            "reviewer",
            "junior",
            json!({"model":FLASH,"continue":resume}),
        )?);
        assert_eq!(reply["text"], "ok", "{reply}");
        assert_eq!(reply["session_id"], "ses_1");
        assert_eq!(
            [
                &reply["input_tokens"],
                &reply["cached_tokens"],
                &reply["output_tokens"]
            ],
            [&json!(13), &json!(3), &json!(3)]
        );
        ids.push(reply["id"].as_str().unwrap().to_owned());
        f.usage(&reply, [13, 3, 3])?;
        assert_eq!(f.room.cost_history()?.len(), ids.len());
    }
    assert_ne!(ids[0], ids[1]);
    let args = json!({"model":FLASH, "continue":ids[0],"dry_run":true});
    let same = data(&f.call("reviewer", "junior", args.clone())?);
    assert_eq!(same["would_start"], true, "{same}");
    bind("second")?;
    let other = data(&f.call("reviewer", "junior", args)?);
    assert_eq!(other["would_start"], false, "{other}");
    assert_eq!(other["role_check"], "accepted");
    assert!(
        other["refusals"]
            .to_string()
            .contains("belongs to a different account"),
        "{other}"
    );
    assert_eq!(job_records(&f.room)?, 2);
    Ok(())
}

#[test]
fn opencode_partial_failure() -> Result<()> {
    let f = Fixture::new()?;
    f.install(
        "opencode",
        &format!("{STEP}\necho 'fatal error' >&2\nexit 1"),
    )?;
    let job = f.run("opencode", json!({}), "failed")?;
    assert!(job["error"].to_string().contains("fatal error"), "{job}");
    f.usage(&job, [13, 3, 3])
}

#[test]
fn opencode_timeouts() -> Result<()> {
    for (body, reason) in [
        (
            "exec /bin/sleep 8",
            "opencode stalled with no output or watched file changes",
        ),
        (
            "for n in 1 2 3 4 5 6 7 8; do printf . >&2; /bin/sleep 1; done",
            "opencode reached the wall time limit",
        ),
    ] {
        let f = Fixture::new()?;
        fs::write(
            f.room.path().join("room.toml"),
            "[calls]\nhard_timeout = '5s'\n",
        )?;
        f.install("opencode", body)?;
        let job = f.run("opencode", json!({"timeout":"2s"}), "timeout")?;
        assert_eq!(job["timeout_seconds"], 2.0);
        assert_eq!(job["hard_timeout_seconds"], 5.0);
        assert!(job["error"].to_string().contains(reason), "{job}");
    }
    Ok(())
}

#[test]
fn devin_confirmations() -> Result<()> {
    const REJECT: &str = "echo 'rejected a tool call that requires confirmation' >&2";
    const REPLY: &str = r#"while [ "$1" != --export ]; do shift; done
echo '{"session_id":"d1"}' > "$2"
echo ok"#;
    for (body, status) in [
        (
            format!("{REJECT}\n{REJECT}\n{REJECT}\nexec /bin/sleep 20"),
            "failed",
        ),
        (
            format!("{REJECT}\n{REJECT}\necho progress >&2\n{REJECT}\n{REJECT}\n{REPLY}"),
            "done",
        ),
        (
            format!(
                "{REPLY}\necho 'Error: Agent error: Your daily usage quota has been exhausted.' >&2"
            ),
            "limit_hit",
        ),
    ] {
        let f = Fixture::new()?;
        f.install("devin", &body)?;
        let job = f.run("devin", json!({"timeout":"10s"}), status)?;
        if status == "failed" {
            assert!(
                job["error"]
                    .to_string()
                    .contains("Devin requires tool approval in non-interactive mode."),
                "{job}"
            );
        } else {
            assert_eq!(job["session"], "d1", "{job}");
            if status == "done" {
                assert_eq!(job["progress"]["text"], "ok", "{job}");
            }
        }
    }
    Ok(())
}

#[test]
fn agy_early_session() -> Result<()> {
    let f = Fixture::new()?;
    f.install(
        "agy",
        r#"echo '{"event":"init","conversation_id":"a"}'
until test -f "$HOME/release"; do /bin/sleep 0.05; done
echo '{"event":"result","result":{"response":"ok"}}'"#,
    )?;
    let id = f.start("agy", json!({"timeout":"15s"}))?;
    let running = wait_for_job_state(&f.room, &format!("id {id}"), |job| job["session"] == "a")?;
    assert_eq!(running["status"], "running", "{running}");
    fs::write(f.dir.path().join("release"), "")?;
    let job = wait_until_settled(&f.room, &id)?;
    assert_eq!(job["status"], "done", "{job}");
    assert_eq!(job["progress"]["text"], "ok", "{job}");
    assert_eq!(job["session"], "a");
    Ok(())
}

#[test]
fn agy_failures() -> Result<()> {
    let f = Fixture::new()?;
    f.install("agy", r#"echo '{"event":"result","result":{"conversation_id":"b","response":" ","usage":{"input_tokens":9}}}'"#)?;
    let job = f.run("agy", json!({}), "failed")?;
    assert!(
        job["error"]
            .to_string()
            .contains("agy returned an empty reply"),
        "{job}"
    );
    f.usage(&job, [9, 0, 0])?;
    let f = Fixture::new()?;
    f.install("agy", r#"echo '{"event":"result","result":{"conversation_id":"c","response":"partial","error":{"code":429}}}'"#)?;
    f.run("agy", json!({}), "limit_hit")?;
    Ok(())
}

#[test]
fn cursor_partial_limit() -> Result<()> {
    let f = Fixture::new()?;
    f.install(
        "agent",
        r#"echo '{"type":"result","session_id":"c","result":"partial"}'
echo "You've hit your usage limit" >&2
exit 1"#,
    )?;
    f.run("cursor", json!({}), "limit_hit")?;
    Ok(())
}

const MONTHLY: &str = "echo 'Error: monthly limit exceeded' >&2\nexit 1";

#[test]
fn copilot_errors() -> Result<()> {
    for (script, status, message) in [
        (
            "echo 'Error: first' >&2\necho 'Error: model unavailable' >&2\nexit 1",
            "failed",
            "Copilot reported an error: model unavailable",
        ),
        (MONTHLY, "limit_hit", "monthly reset"),
    ] {
        let f = Fixture::new()?;
        f.install("copilot", script)?;
        let job = f.run("copilot", json!({}), status)?;
        assert!(job["error"].to_string().contains(message), "{job}");
    }
    Ok(())
}

#[test]
fn copilot_saved_work() -> Result<()> {
    let fixture = WorktreeFixture::new(true, "required")?;
    let project = fixture.room.workspace();
    fs::write(project.join("probe.txt"), "before\n")?;
    fixture.git(&project, &["add", "probe.txt"])?;
    fixture.git(&project, &["commit", "-m", "add probe"])?;
    let f = Fixture {
        dir: fixture.root,
        room: fixture.room,
    };
    f.install("copilot", &format!("echo after > probe.txt\n{MONTHLY}"))?;
    // Give the router a real second choice. The stop must keep the job on Copilot.
    f.routing("[copilot]\nweight = 10\n[codex]\nweight = 1\n")?;
    let args = json!({"tier":"light","model":"auto","read_only":false,"paths":["probe.txt"],"worktree":true,"background":true});
    let dry = f.preview("auto", "junior", args.clone())?;
    assert_eq!(dry["attempts"][0]["agent"], "copilot", "{dry}");
    assert_eq!(dry["attempts"][1]["agent"], "codex", "{dry}");
    let started = data(&f.call("auto", "junior", args)?);
    let job = wait_until_settled(&f.room, started["id"].as_str().context("no job id")?)?;
    assert_eq!(job["status"], "stopped_at_limit", "{job}");
    assert_eq!(job["stop"]["kind"], "provider_window", "{job}");
    assert_eq!(job["work"]["files"], json!(["probe.txt"]), "{job}");
    let patch = fs::read_to_string(job["work"]["patch"].as_str().context("saved patch")?)?;
    assert!(patch.contains("+after"), "{patch}");
    assert_eq!(fs::read_to_string(project.join("probe.txt"))?, "before\n");
    assert_eq!(job["agent"], "copilot");
    assert_eq!(job_records(&f.room)?, 1);
    Ok(())
}

#[test]
fn copilot_timeout() -> Result<()> {
    let f = Fixture::new()?;
    f.install(
        "copilot",
        r#"echo '{"type":"session.start","data":{"sessionId":"s1"}}'
dir="$HOME/.copilot/session-state/s1"
/bin/mkdir -p "$dir"
echo '{"type":"session.usage_record","data":{"usage":{"inputTokens":7}}}' >> "$dir/events.jsonl"
exec /bin/sleep 8"#,
    )?;
    let job = f.run("copilot", json!({"timeout":"2s"}), "timeout")?;
    assert!(
        job["error"].to_string().contains("copilot stalled"),
        "{job}"
    );
    f.usage(&job, [7, 0, 0])
}
