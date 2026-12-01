use std::process::Command;

use anyhow::{Result, bail, ensure};
use chrono::{DateTime, TimeDelta, Utc};
use serde_json::{Value, json};

use crate::{
    adapter::{self, Adapter, Config, Turn, Usage, command, json_lines, spawn, tokens, turn},
    quota::{AGY_CACHE, Quota, cache_dir, read_agy, write_cache},
    room::Room,
};

#[derive(Default)]
pub struct Agy(pub Config);

impl Adapter for Agy {
    fn name(&self) -> &str {
        "agy"
    }

    fn call(&self, room: &Room, prompt: &str) -> Result<Turn> {
        adapter::call(self.name(), room, &self.0, prompt, |session, prompt| {
            let mut cmd = command(self.name(), &room.workspace());
            if let Some(dir) = room.notes_dir() {
                cmd.arg("--add-dir").arg(dir);
            }
            cmd.args(["-p", prompt, "--output-format", "json"]);
            if let Some(id) = session {
                cmd.args(["--conversation", id]);
            }
            self.0.model_arg(&mut cmd, "--model");
            let output = spawn(cmd, self.0.timeout, |_| Ok(()))?;
            let now = Utc::now();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            // A successful reply can quote an error as ordinary conversation text.
            let parsed = output.status.success().then(|| parse(&output.stdout));
            if let Some(Ok(turn)) = parsed {
                return Ok(turn);
            }
            if let Some(reset) = quota_reset(&format!("{stderr}\n{stdout}"), now) {
                let record = json!({"status": 429, "resets_at": reset, "read_at": now});
                write_cache(&cache_dir(&self.0.home), AGY_CACHE, &record)?;
                bail!("agy quota exhausted until {reset}");
            }
            output.ensure_success("agy")?;
            parsed.expect("successful status")
        })
    }

    fn interactive_cmd(&self, room: &Room) -> Option<Command> {
        let id = room.session(self.name())?;
        let mut cmd = command(self.name(), &room.workspace());
        if let Some(dir) = room.notes_dir() {
            cmd.arg("--add-dir").arg(dir);
        }
        cmd.args(["--conversation", &id]);
        Some(cmd)
    }

    fn quota(&self, room: &Room) -> Quota {
        read_agy(&self.0.home, room.path(), Utc::now())
    }
}

pub(crate) fn event_text(event: &Value) -> Option<&str> {
    (event["conversation_id"].is_string()
        && event["status"]
            .as_str()
            .is_none_or(|status| status.eq_ignore_ascii_case("SUCCESS")))
    .then(|| event["response"].as_str())
    .flatten()
}

fn parse(bytes: &[u8]) -> Result<Turn> {
    let response = serde_json::from_slice::<Value>(bytes)
        .ok()
        .or_else(|| {
            json_lines(bytes)
                .filter(|event| event["conversation_id"].is_string())
                .last()
        })
        .ok_or_else(|| anyhow::anyhow!("agy did not return a JSON reply"))?;
    ensure!(
        response["status"]
            .as_str()
            .is_none_or(|status| status.eq_ignore_ascii_case("SUCCESS")),
        "agy reported a failed turn"
    );
    let usage = &response["usage"];
    turn(
        response["conversation_id"].as_str(),
        event_text(&response),
        Usage {
            input_tokens: tokens(usage, "input_tokens"),
            cached_tokens: tokens(usage, "cache_read_tokens"),
            output_tokens: tokens(usage, "output_tokens"),
        },
    )
}

fn quota_reset(message: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let lower = message.to_ascii_lowercase();
    let is_429 = lower
        .split(|ch: char| !ch.is_ascii_digit())
        .any(|part| part == "429");
    let exhausted = ["quota exhausted", "resource_exhausted", "quota reached"]
        .iter()
        .any(|reason| lower.contains(reason));
    if !is_429 || !exhausted {
        return None;
    }
    if let Some((_, suffix)) = lower.split_once("resets in ") {
        let duration = suffix
            .trim_start()
            .split(|ch: char| !ch.is_ascii_alphanumeric())
            .next()?;
        let mut remaining = duration;
        let mut seconds = 0_i64;
        while !remaining.is_empty() {
            let end = remaining.find(|ch: char| !ch.is_ascii_digit())?;
            let amount = remaining[..end].parse::<i64>().ok()?;
            let factor = match remaining.as_bytes()[end] {
                b'd' => 86400,
                b'h' => 3600,
                b'm' => 60,
                b's' => 1,
                _ => return None,
            };
            seconds = seconds.checked_add(amount.checked_mul(factor)?)?;
            remaining = &remaining[end + 1..];
        }
        return now.checked_add_signed(TimeDelta::try_seconds(seconds)?);
    }
    let index = lower.find("resets at ")? + "resets at ".len();
    let reset = message[index..]
        .split_whitespace()
        .next()?
        .trim_end_matches(['.', '"', ',', ')']);
    DateTime::parse_from_rfc3339(reset)
        .ok()
        .map(|time| time.to_utc())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_reply_and_quota_error() -> Result<()> {
        let reply = parse(br#"{"conversation_id":"chat-1","status":"SUCCESS","response":"Done","usage":{"input_tokens":14,"cache_read_tokens":3,"output_tokens":8}}"#)?;
        assert_eq!(reply.session_id, "chat-1");
        assert_eq!(reply.text, "Done");
        assert_eq!(
            reply.usage,
            Usage {
                input_tokens: 14,
                cached_tokens: 3,
                output_tokens: 8
            }
        );
        let now = DateTime::from_timestamp_secs(0).unwrap();
        assert_eq!(
            quota_reset(
                "429 RESOURCE_EXHAUSTED: Quota exhausted. Resets in 163h36m53s.",
                now
            ),
            Some(now + TimeDelta::seconds(163 * 3600 + 36 * 60 + 53))
        );
        Ok(())
    }
}
