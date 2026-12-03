use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

use anyhow::Result;
use chrono::{TimeDelta, Utc};
use serde_json::json;

fn statusline(home: &Path, args: &[&str], input: &[u8]) -> Result<Output> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_roomia"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(input)?;
    let output = child.wait_with_output()?;
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    Ok(output)
}

#[test]
fn discovers_rooms_and_stays_silent_on_garbage_or_missing_room() -> Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path();
    let room = home.join("project/.roomia");
    let other = home.join("elsewhere");
    fs::create_dir_all(room.join("jobs"))?;
    fs::create_dir_all(other.join("jobs"))?;
    let entry = |id: &str, chair| {
        serde_json::to_vec(&json!({
            "id":id, "chair":chair, "agent":"codex", "started":Utc::now(), "status":"running",
        }))
    };
    fs::write(room.join("jobs/prj01.json"), entry("prj01", 1)?)?;
    fs::write(other.join("jobs/oth01.json"), entry("oth01", 2)?)?;
    let input = serde_json::to_vec(&json!({
        "workspace":{"project_dir":home.join("project")},"cwd":home
    }))?;
    let args = ["statusline", "--no-color"];
    assert!(statusline(home, &args, &input)?.stdout.is_empty());
    fs::write(room.join("routing.toml"), "")?;
    assert!(
        statusline(home, &args, &input)?
            .stdout
            .starts_with("\u{ec81} #1 ".as_bytes())
    );
    let cwd = serde_json::to_vec(&json!({"cwd":home.join("project")}))?;
    assert!(
        statusline(home, &args, &cwd)?
            .stdout
            .starts_with("\u{ec81} #1 ".as_bytes())
    );
    let explicit = [
        "statusline",
        "--room",
        other.to_str().unwrap(),
        "--no-color",
    ];
    assert!(
        statusline(home, &explicit, &input)?
            .stdout
            .starts_with("\u{ec81} #2 ".as_bytes())
    );
    assert!(statusline(home, &explicit, b"{garbage")?.stdout.is_empty());
    Ok(())
}

#[test]
fn saves_the_leaders_quota_even_when_there_are_no_jobs() -> Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path();
    let room = home.join(".roomia");
    fs::create_dir(&room)?;
    fs::write(room.join("room.toml"), "")?;
    let now = Utc::now();
    let five = now + TimeDelta::hours(4);
    let seven = now + TimeDelta::days(6);
    let payload = serde_json::to_vec(&json!({
        "cwd":home,
        "rate_limits":{
            "five_hour":{"used_percentage":42,"resets_at":five.timestamp()},
            "seven_day":{"used_percentage":81,"resets_at":seven},
        }
    }))?;
    assert!(
        statusline(home, &["statusline"], &payload)?
            .stdout
            .is_empty()
    );
    let quota = Command::new(env!("CARGO_BIN_EXE_roomia"))
        .args(["--room", room.to_str().unwrap(), "quota"])
        .env_clear()
        .env("HOME", home)
        .output()?;
    assert!(quota.status.success());
    let quota = String::from_utf8(quota.stdout)?;
    assert!(
        quota
            .lines()
            .any(|line| line.starts_with("claude") && line.contains("42%"))
    );
    assert!(
        quota
            .lines()
            .any(|line| line.starts_with("claude") && line.contains("81%"))
    );
    let cache = home.join(".cache/roomia/claude-rate.json");
    let original = fs::read(&cache)?;
    assert_eq!(original.iter().filter(|&&byte| byte == b'\n').count(), 2);
    statusline(home, &["statusline"], &payload)?;
    assert_eq!(fs::read(cache)?, original);
    Ok(())
}

#[test]
fn saves_the_leaders_quota_from_a_folder_without_a_room() -> Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path();
    let elsewhere = home.join("notes");
    fs::create_dir(&elsewhere)?;
    let payload = serde_json::to_vec(&json!({
        "workspace": {"project_dir": elsewhere}, "cwd": elsewhere,
        "rate_limits": {"five_hour": {
            "used_percentage": 37, "resets_at": (Utc::now() + TimeDelta::hours(2)).timestamp()
        }}
    }))?;
    assert!(
        statusline(home, &["statusline"], &payload)?
            .stdout
            .is_empty()
    );
    let cache = fs::read_to_string(home.join(".cache/roomia/claude-rate.json"))?;
    assert!(cache.contains("0.37"));
    Ok(())
}

#[test]
fn caches_claude_statusline_readings_per_account() -> Result<()> {
    let root = tempfile::tempdir()?;
    let home = root.path();
    let room = roomia_core::room::Room::init(home.join(".roomia"))?;
    let second = home.join("second");
    fs::create_dir(&second)?;
    fs::write(
        room.path().join("routing.toml"),
        "[claude2]\nadapter = 'claude'\nconfig_dir = '~/second'\n\
         [claude-review]\nadapter = 'claude'\n",
    )?;
    let reading = |used| {
        serde_json::to_vec(&json!({
            "cwd": home,
            "rate_limits": {"five_hour": {
                "used_percentage": used, "resets_at": (Utc::now() + TimeDelta::hours(4)).timestamp()
            }}
        }))
    };
    statusline(home, &["statusline"], &reading(21)?)?;
    let mut child = Command::new(env!("CARGO_BIN_EXE_roomia"))
        .arg("statusline")
        .env_clear()
        .env("HOME", home)
        .env("CLAUDE_CONFIG_DIR", &second)
        .stdin(Stdio::piped())
        .spawn()?;
    child.stdin.take().unwrap().write_all(&reading(66)?)?;
    assert!(child.wait()?.success());
    let output = Command::new(env!("CARGO_BIN_EXE_roomia"))
        .arg("--room")
        .arg(room.path())
        .arg("quota")
        .env_clear()
        .env("HOME", home)
        .output()?;
    assert!(output.status.success());
    let output = String::from_utf8(output.stdout)?;
    assert!(
        output
            .lines()
            .any(|line| line.starts_with("claude (claude-review)") && line.contains("21%"))
    );
    assert!(
        output
            .lines()
            .any(|line| line.starts_with("claude2 ") && line.contains("66%"))
    );
    Ok(())
}
