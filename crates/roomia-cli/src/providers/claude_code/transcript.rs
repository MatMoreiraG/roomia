use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    path::Path,
};

use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct TranscriptUser {
    #[serde(rename = "type")]
    kind: String,
    timestamp: DateTime<Utc>,
    message: Option<Value>,
    #[serde(default)]
    is_meta: bool,
    #[serde(default)]
    is_sidechain: bool,
    #[serde(default)]
    is_compact_summary: bool,
    #[serde(default)]
    is_synthetic: bool,
    tool_use_result: Option<serde::de::IgnoredAny>,
    source_tool_assistant_uuid: Option<serde::de::IgnoredAny>,
}

impl TranscriptUser {
    fn is_prompt(&self) -> bool {
        if self.kind != "user"
            || self.is_meta
            || self.is_sidechain
            || self.is_compact_summary
            || self.is_synthetic
            || self.tool_use_result.is_some()
            || self.source_tool_assistant_uuid.is_some()
        {
            return false;
        }
        let Some(message) = &self.message else {
            return false;
        };
        if message["role"].as_str().is_some_and(|role| role != "user") {
            return false;
        }
        let real_text = |text: &str| {
            let text = text.trim();
            !text.is_empty()
                && ![
                    "<local-command-caveat>",
                    "<local-command-stdout>",
                    "<local-command-stderr>",
                    "<task-notification>",
                ]
                .into_iter()
                .any(|tag| text.starts_with(tag))
        };
        let content = &message["content"];
        content.as_str().is_some_and(real_text)
            || content.as_array().is_some_and(|blocks| {
                !blocks.iter().any(|block| block["type"] == "tool_result")
                    && blocks.iter().any(|block| {
                        block["type"] == "text" && block["text"].as_str().is_some_and(real_text)
                    })
            })
    }
}

#[derive(Deserialize)]
struct TranscriptTime {
    timestamp: DateTime<Utc>,
}

// A removed job needs no older prompts. If fewer than the limit follow a job,
// all of its prompts (including the first) are in this suffix.
pub(super) fn recent_prompts(
    path: &Path,
    cutoff: DateTime<Utc>,
    now: DateTime<Utc>,
    limit: usize,
) -> io::Result<Vec<DateTime<Utc>>> {
    let mut file = File::open(path)?;
    let mut offset = file.metadata()?.len();
    let mut block = [0; 64 * 1024];
    let mut carry = Vec::new();
    let mut prompts = Vec::new();
    while offset > 0 {
        let size = offset.min(block.len() as u64) as usize;
        offset -= size as u64;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut block[..size])?;
        let mut parts = block[..size].rsplit(|&byte| byte == b'\n').peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() && offset != 0 {
                carry.extend(part.iter().rev());
                break;
            }
            let line = if carry.is_empty() {
                part
            } else {
                carry.extend(part.iter().rev());
                carry.reverse();
                &carry
            };
            if let Ok(line) = str::from_utf8(line) {
                if line.contains("\"user\"")
                    && let Ok(entry) = serde_json::from_str::<TranscriptUser>(line)
                    && entry.is_prompt()
                {
                    if entry.timestamp <= cutoff {
                        return Ok(prompts);
                    }
                    if entry.timestamp <= now {
                        prompts.push(entry.timestamp);
                        if prompts.len() == limit {
                            return Ok(prompts);
                        }
                    }
                } else if let Some((_, value)) = line.rsplit_once("\"timestamp\"")
                    && let Some((_, value)) = value.split_once(':')
                    && let Some(Ok(time)) = serde_json::Deserializer::from_str(value)
                        .into_iter::<DateTime<Utc>>()
                        .next()
                    && time <= cutoff
                    && serde_json::from_str::<TranscriptTime>(line)
                        .is_ok_and(|entry| entry.timestamp <= cutoff)
                {
                    return Ok(prompts);
                }
            }
            carry.clear();
        }
    }
    Ok(prompts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn at(seconds_ago: i64) -> DateTime<Utc> {
        DateTime::from_timestamp_secs(1_800_000_000 - seconds_ago).unwrap()
    }

    #[test]
    fn reads_real_user_prompts_from_a_jsonl_tail() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("transcript.jsonl");
        let lines = [
            json!({"type":"user","timestamp":at(600),"message":{"role":"user","content":"Old prompt"}}),
            json!({"type":"user","timestamp":at(60),"message":{"role":"user","content":"First prompt"}}),
            json!({"type":"user","timestamp":at(50),"toolUseResult":{"stdout":"x".repeat(70_000)},"message":{"role":"user","content":[{"type":"tool_result","content":"result"}]}}),
            json!({"type":"user","timestamp":at(45),"message":{"role":"user","content":[{"type":"tool_result","content":"result"}]}}),
            json!({"type":"user","timestamp":at(40),"isMeta":true,"message":{"role":"user","content":"Generated"}}),
            json!({"type":"user","timestamp":at(32),"isCompactSummary":true,"message":{"role":"user","content":"Summary"}}),
            json!({"type":"user","timestamp":at(25),"message":{"role":"user","content":[{"type":"image"},{"type":"text","text":"Second prompt"}]}}),
            json!({"type":"assistant","timestamp":at(20),"message":{"content":[{"type":"text","text":"Reply"}]}}),
            json!({"type":"user","timestamp":at(10),"isSidechain":true,"message":{"role":"user","content":"Subagent task"}}),
        ];
        let contents = lines
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, format!("{contents}\n{{broken"))?;
        assert_eq!(recent_prompts(&path, at(100), at(0), 5)?, [at(25), at(60)]);
        assert_eq!(recent_prompts(&path, at(100), at(0), 1)?, [at(25)]);
        Ok(())
    }
}
