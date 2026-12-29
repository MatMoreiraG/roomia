use super::*;

/// A tool reply as MCP text, with the posture reminder when one is due: a `posture` field on an
/// object, else a last line.
pub(super) fn reply_text(
    reply: Result<Value>,
    reminder: Option<String>,
    inbox: Option<String>,
    lesson_notices: Vec<String>,
) -> (String, bool) {
    let (mut text, is_error) = match reply {
        Ok(Value::Object(mut object)) => {
            if let Some(line) = reminder {
                object.insert("posture".into(), line.into());
            }
            if let Some(line) = inbox {
                object.insert("inbox".into(), line.into());
            }
            if !lesson_notices.is_empty() {
                object.insert("lesson_notices".into(), json!(lesson_notices));
            }
            return (Value::Object(object).to_string(), false);
        }
        Ok(Value::String(text)) => (text, false),
        Ok(value) => (value.to_string(), false),
        Err(error) => (format!("{error:#}"), true),
    };
    if let Some(line) = reminder {
        text.push_str(&format!("\n\n{line}"));
    }
    if let Some(line) = inbox {
        text.push_str(&format!("\ninbox: {line}"));
    }
    for notice in lesson_notices {
        text.push('\n');
        text.push_str(&notice);
    }
    (text, is_error)
}

fn clipped(text: &str, limit: usize) -> Option<String> {
    let count = text.chars().count();
    if count <= limit {
        return None;
    }
    let tail_chars = limit / 4;
    let head = text.char_indices().nth(limit - tail_chars)?.0;
    let tail = text.char_indices().rev().nth(tail_chars - 1)?.0;
    Some(format!(
        "{}\n[… {} characters omitted …]\n{}",
        &text[..head],
        count - limit,
        &text[tail..]
    ))
}

const RETAINED_WORKTREE_PREFIX: &str = "Job worktree retained at ";

fn parse_retained_path(line: &str) -> Option<(&str, &str)> {
    let rest = line.strip_prefix(RETAINED_WORKTREE_PREFIX)?;
    if let Some(after_quote) = rest.strip_prefix('\'') {
        let mut i = 0;
        let bytes = after_quote.as_bytes();
        while i < bytes.len() {
            if bytes[i] == b'\'' {
                if after_quote[i..].starts_with("'\\''") {
                    i += 4;
                    continue;
                }
                let path = &after_quote[..i];
                let tail = &after_quote[i + 1..];
                return (!path.is_empty()).then_some((path, tail));
            }
            i += 1;
        }
        return None;
    }
    let end = rest
        .find(" on ")
        .or_else(|| rest.find(|ch: char| ch.is_whitespace()))
        .unwrap_or(rest.len());
    let path = rest[..end].trim_end_matches('.');
    let tail = &rest[path.len()..];
    (!path.is_empty()).then_some((path, tail))
}

fn recovery_key(block: &str) -> Option<(String, String)> {
    let block = block.trim();
    let (first, rest) = block.split_once('\n').unwrap_or((block, ""));
    let (path, first_tail) = parse_retained_path(first)?;
    let advice = if rest.is_empty() {
        first_tail.trim().to_owned()
    } else {
        format!("{}\n{}", first_tail.trim(), rest.trim())
    };
    Some((path.to_owned(), advice))
}

fn error_contains_recovery(error: &str, block: &str) -> bool {
    let block = block.trim();
    if block.is_empty() {
        return false;
    }
    let mut offset = 0;
    while let Some(rel) = error[offset..].find(block) {
        let start = offset + rel;
        let end = start + block.len();
        let boundary_before = start == 0 || error.as_bytes()[start - 1] == b'\n';
        let boundary_after =
            end == error.len() || error[end..].starts_with('\n') || error[end..].starts_with(": ");
        if boundary_before && boundary_after {
            return true;
        }
        offset = error[start..]
            .chars()
            .next()
            .map_or(error.len(), |ch| start + ch.len_utf8());
    }
    false
}

fn strip_line_aligned_block(text: &str, block: &str) -> String {
    let block = block.trim();
    if block.is_empty() {
        return text.to_owned();
    }
    let mut out = text.to_owned();
    let mut search_from = 0;
    while let Some(rel) = out[search_from..].find(block) {
        let start = search_from + rel;
        let end = start + block.len();
        let at_line_start = start == 0 || out.as_bytes()[start - 1] == b'\n';
        let at_line_end = end == out.len() || out.as_bytes()[end] == b'\n';
        if at_line_start && at_line_end {
            let remove_start = if start > 0 && end == out.len() {
                start - 1
            } else {
                start
            };
            let remove_end = if end < out.len() && out.as_bytes()[end] == b'\n' {
                end + 1
            } else {
                end
            };
            out.replace_range(remove_start..remove_end, "");
            search_from = remove_start;
        } else {
            search_from = out[start..]
                .chars()
                .next()
                .map_or(out.len(), |ch| start + ch.len_utf8());
        }
    }
    out
}

fn retained_blocks(text: &str) -> Vec<&str> {
    let mut starts = Vec::new();
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        if line.starts_with(RETAINED_WORKTREE_PREFIX) {
            starts.push(offset);
        }
        offset += line.len();
    }
    let mut blocks = Vec::with_capacity(starts.len());
    for (index, &start) in starts.iter().enumerate() {
        let end = starts.get(index + 1).copied().unwrap_or(text.len());
        let block = text[start..end].trim_end_matches('\n');
        if !block.is_empty() {
            blocks.push(block);
        }
    }
    blocks
}

fn dedupe_recovery_field(
    text: &str,
    error: Option<&str>,
    seen_keys: &mut HashSet<(String, String)>,
    seen_blocks: &mut Vec<String>,
) -> Option<String> {
    let mut out = text.to_owned();
    for block in seen_blocks.iter() {
        out = strip_line_aligned_block(&out, block);
    }
    let blocks: Vec<String> = retained_blocks(&out)
        .into_iter()
        .map(str::to_owned)
        .collect();
    for block in blocks {
        let Some(key) = recovery_key(&block) else {
            continue;
        };
        let duplicate = seen_keys.contains(&key)
            || error.is_some_and(|err| error_contains_recovery(err, &block));
        if duplicate {
            out = strip_line_aligned_block(&out, &block);
            if seen_keys.insert(key) {
                seen_blocks.push(block);
            }
        } else {
            seen_keys.insert(key);
            seen_blocks.push(block);
        }
    }
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

/// Emits one retained-worktree recovery block per `(path, advice)` across structured fields
/// (`merge.recovery`, `workspace_warning`, `warning`, `warnings`) while leaving `error` untouched.
fn dedupe_worktree_recovery(object: &mut Map<String, Value>) {
    let error = object
        .get("error")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let mut seen_keys = HashSet::new();
    let mut seen_blocks = Vec::new();

    if let Some(merge) = object.get_mut("merge").and_then(Value::as_object_mut)
        && let Some(recovery) = merge.get("recovery").and_then(Value::as_str)
    {
        match dedupe_recovery_field(recovery, error.as_deref(), &mut seen_keys, &mut seen_blocks) {
            Some(cleaned) => {
                merge.insert("recovery".into(), cleaned.into());
            }
            None => {
                merge.remove("recovery");
            }
        }
    }

    for field in ["workspace_warning", "warning"] {
        if let Some(text) = object.get(field).and_then(Value::as_str) {
            match dedupe_recovery_field(text, error.as_deref(), &mut seen_keys, &mut seen_blocks) {
                Some(cleaned) => {
                    object.insert(field.into(), cleaned.into());
                }
                None => {
                    object.remove(field);
                }
            }
        }
    }

    if let Some(items) = object.get_mut("warnings").and_then(Value::as_array_mut) {
        let mut kept = Vec::with_capacity(items.len());
        for item in items.drain(..) {
            if let Some(text) = item.as_str() {
                if let Some(cleaned) =
                    dedupe_recovery_field(text, error.as_deref(), &mut seen_keys, &mut seen_blocks)
                {
                    kept.push(cleaned.into());
                }
            } else {
                kept.push(item);
            }
        }
        if kept.is_empty() {
            object.remove("warnings");
        } else {
            *items = kept;
        }
    }
}

pub(super) fn job_reply(reply: Result<Value>, full: bool) -> Result<Value> {
    let mut value = reply.map_err(|error| {
        if full {
            return error;
        }
        let message = format!("{error:#}");
        match clipped(&message, 2000) {
            Some(message) => anyhow::anyhow!("{message}\nFull details are in the job record."),
            None => error,
        }
    })?;
    if let Some(object) = value.as_object_mut() {
        dedupe_worktree_recovery(object);
        if let Some(warning) = object.get("warning").and_then(Value::as_str)
            && object
                .get("warnings")
                .and_then(Value::as_array)
                .is_some_and(|items| {
                    items
                        .iter()
                        .all(|item| item.as_str().is_some_and(|item| warning.contains(item)))
                })
        {
            object.remove("warnings");
        }
        if !full {
            // The merge queue already caps its excerpt.
            // `diff` is only in a provisional result.
            for (key, limit) in [
                ("text", 4000),
                ("diff", 8000),
                ("warning", 1200),
                ("error", 2000),
            ] {
                if let Some(text) = object.get(key).and_then(Value::as_str)
                    && let Some(preview) = clipped(text, limit)
                {
                    object.insert(key.into(), preview.into());
                    object.insert(
                        "full_result".into(),
                        "Use job_result with full=true.".into(),
                    );
                }
            }
        }
    }
    Ok(value)
}

/// The `inbox` reply: up to `limit` rows, grouping unread spend rises by account within the page.
/// The cursor moves to `through_seq` once the reply is written.
pub(super) fn inbox_reply(inbox: roomia_core::jobs::Inbox, limit: usize) -> Result<Value> {
    let mut spend_rows = HashMap::<String, usize>::new();
    let mut rows: Vec<(events::Event, usize)> = Vec::new();
    let mut more = false;
    for event in inbox.unread {
        let account = (event.kind == events::Kind::Spend)
            .then_some(event.agent.as_ref())
            .flatten();
        if let Some(&index) = account.and_then(|account| spend_rows.get(account)) {
            let (latest, count) = &mut rows[index];
            *latest = event;
            *count += 1;
            continue;
        }
        if rows.len() == limit {
            // Stop at the first event needing another row, so no job is skipped.
            more = true;
            break;
        }
        if let Some(account) = account {
            spend_rows.insert(account.clone(), rows.len());
        }
        rows.push((event, 1));
    }
    rows.sort_by_key(|(event, _)| event.seq);
    let through = match rows.last() {
        Some((event, _)) if more => event.seq,
        _ => inbox.last_seq,
    };
    let events = rows
        .into_iter()
        .map(|(mut event, count)| {
            if count > 1 {
                event.line.push_str(&format!(" ({count} rises)"));
            }
            let mut value = serde_json::to_value(event)?;
            if let Some(object) = value.as_object_mut() {
                object.remove("key");
            }
            Ok(value)
        })
        .collect::<Result<Vec<_>>>()?;
    let mut reply = json!({"events": events, "through_seq": through});
    if !inbox.already_delivered.is_empty() {
        reply["already_delivered"] = json!(inbox.already_delivered);
    }
    if more {
        reply["more"] = true.into();
        reply["note"] = "More events are unread: call inbox again.".into();
    }
    Ok(reply)
}

pub(super) fn job_selector(value: &Value) -> Result<String> {
    if let Some(chair) = value.as_u64() {
        return Ok(chair.to_string());
    }
    value
        .as_str()
        .map(str::to_owned)
        .context("job selector must be a chair number or a string")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_reply_keeps_the_merge_excerpt_and_clips_other_previews() -> Result<()> {
        let excerpt = "é".repeat(merge_queue::EXCERPT_CHARS);
        let original = json!({
            "text": "a".repeat(4001),
            "warning": "b".repeat(1201),
            "error": "c".repeat(2001),
            "worktree_merge_blocked": true,
            "merge": {"state": "tests_failed", "excerpt": excerpt},
        });
        let compact = job_reply(Ok(original.clone()), false)?;
        assert_eq!(compact["merge"]["excerpt"], excerpt);
        for field in ["text", "warning", "error"] {
            assert!(
                compact[field]
                    .as_str()
                    .unwrap()
                    .contains("1 characters omitted")
            );
        }
        assert!(compact["full_result"].is_string());
        assert_eq!(job_reply(Ok(original.clone()), true)?, original);
        Ok(())
    }

    #[test]
    fn job_reply_emits_retained_worktree_recovery_once_and_keeps_failure_reason() -> Result<()> {
        let path = "/tmp/roomia-worktrees/job-a/checkout";
        let recovery = format!(
            "Job worktree retained at '{path}' on 'roomia/job/a'.\n\
             Inspect it with `git -C '{path}' status`."
        );
        let blocked = json!({
            "status": "blocked",
            "error": "tests failed: 2 failures in mcp",
            "warning": format!("Automatic merge blocked: tests failed\n{recovery}"),
            "workspace_warning": recovery,
            "warnings": [recovery, "low quota on codex"],
            "worktree_merge_blocked": true,
            "merge": {
                "state": "tests_failed",
                "reason": "tests failed",
                "recovery": recovery,
            },
        });
        for full in [false, true] {
            let reply = job_reply(Ok(blocked.clone()), full)?;
            let serialized = serde_json::to_string(&reply)?;
            assert_eq!(
                serialized.matches(RETAINED_WORKTREE_PREFIX).count(),
                1,
                "full={full}: {reply:#}"
            );
            assert_eq!(reply["merge"]["recovery"], recovery);
            assert_eq!(reply["warning"], "Automatic merge blocked: tests failed");
            assert!(reply.get("workspace_warning").is_none());
            assert_eq!(reply["warnings"], json!(["low quota on codex"]));
            assert_eq!(reply["error"], "tests failed: 2 failures in mcp");
        }
        Ok(())
    }

    #[test]
    fn job_reply_keeps_distinct_worktrees_and_never_alters_error_text() -> Result<()> {
        let recovery_a = "Job worktree retained at '/tmp/wt/a' on 'roomia/job/a'.\n\
                          Inspect it with `git -C '/tmp/wt/a' status`.";
        let recovery_b = "Job worktree retained at '/tmp/wt/b' on 'roomia/job/b'.\n\
                          Inspect it with `git -C '/tmp/wt/b' status`.";
        let two_worktrees = json!({
            "status": "blocked",
            "error": "merge conflict in Cargo.toml",
            "warning": format!("Automatic merge blocked: conflict\n{recovery_b}"),
            "merge": {
                "state": "conflict",
                "recovery": recovery_a,
            },
        });
        let reply = job_reply(Ok(two_worktrees), false)?;
        let serialized = serde_json::to_string(&reply)?;
        assert_eq!(serialized.matches(RETAINED_WORKTREE_PREFIX).count(), 2);
        assert_eq!(reply["merge"]["recovery"], recovery_a);
        assert!(reply["warning"].as_str().unwrap().contains("/tmp/wt/b"));
        assert_eq!(reply["error"], "merge conflict in Cargo.toml");

        let error_with_recovery = format!("{recovery_a}: codex exited with status 1");
        let failed = json!({
            "status": "failed",
            "error": error_with_recovery,
            "workspace_warning": recovery_a,
        });
        let reply = job_reply(Ok(failed), false)?;
        assert_eq!(reply["error"], error_with_recovery);
        assert!(reply.get("workspace_warning").is_none());
        Ok(())
    }

    #[test]
    fn the_inbox_groups_a_spend_backlog_without_skipping_jobs() {
        let at = Utc::now();
        let rise = roomia_core::spend::Unexplained {
            account: "codex".into(),
            window: "5 h".into(),
            from: at - chrono::Duration::minutes(1),
            to: at,
            before: 10.0,
            after: 14.0,
        };
        let mut spend = events::spend(&[&rise], str::to_owned).remove(0);
        spend.seq = 1;
        let mut job = spend.clone();
        job.kind = events::Kind::Finished;
        job.job = Some("inb1".into());
        job.seq = 2;
        let mut unread = vec![spend.clone(), job.clone()];
        for seq in 3..=200 {
            spend.seq = seq;
            unread.push(spend.clone());
        }
        job.seq = 201;
        job.job = Some("inb2".into());
        unread.push(job);
        let inbox = roomia_core::jobs::Inbox {
            last_seq: 201,
            unread,
            ..Default::default()
        };
        let reply = inbox_reply(inbox, 2).unwrap();
        let rows = reply["events"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["job"], "inb1");
        assert_eq!(rows[1]["seq"], 200);
        assert!(rows[1]["line"].as_str().unwrap().ends_with("(199 rises)"));
        assert_eq!(reply["through_seq"], 200);
        assert_eq!(reply["more"], true);
    }

    #[test]
    fn the_posture_reminder_is_a_field_on_objects_and_a_last_line_elsewhere() {
        let line = || Some("Posture now conserve, was balanced (5h 85% used): x.".to_owned());
        let (text, error) = reply_text(Ok(json!({"id": "a"})), line(), None, Vec::new());
        assert!(!error);
        assert_eq!(
            serde_json::from_str::<Value>(&text).unwrap()["posture"],
            line().unwrap()
        );
        let (text, _) = reply_text(Ok("table".into()), line(), None, Vec::new());
        assert_eq!(text, format!("table\n\n{}", line().unwrap()));
        let (text, error) = reply_text(
            Err(anyhow::anyhow!("quota reached")),
            line(),
            None,
            Vec::new(),
        );
        assert!(error && text.starts_with("quota reached\n\nPosture now conserve"));
        assert_eq!(
            reply_text(Ok("table".into()), None, None, Vec::new()),
            ("table".into(), false)
        );
    }
}
