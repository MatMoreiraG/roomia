use super::*;

/// Shared tool call data: room, arguments, connection, and typed-argument readers.
pub(super) struct ToolContext<'a, W: Fn(Option<Value>)> {
    pub(super) room: &'a Room,
    pub(super) args: &'a Value,
    pub(super) connection: &'a Connection,
    pub(super) write: &'a W,
}

impl<W: Fn(Option<Value>)> ToolContext<'_, W> {
    pub(super) fn string(&self, key: &str) -> Result<&str> {
        self.args[key]
            .as_str()
            .with_context(|| format!("{key} must be a string"))
    }

    pub(super) fn kind(&self) -> Result<Option<String>> {
        self.args
            .get("kind")
            .map(|_| self.string("kind").map(str::to_owned))
            .transpose()
    }

    fn job(&self) -> Result<String> {
        job_selector(&self.args["id"])
    }

    pub(super) fn flag(&self, key: &str) -> Result<bool> {
        self.args
            .get(key)
            .map(|value| {
                value
                    .as_bool()
                    .with_context(|| format!("{key} must be a boolean"))
            })
            .transpose()
            .map(|value| value.unwrap_or(false))
    }

    /// The leader's session-length guess and reason for the call.
    pub(super) fn ask(&self) -> Result<(action_cost::Ask, Option<String>)> {
        let session_hours = self
            .args
            .get("session_hours")
            .map(|value| {
                value
                    .as_f64()
                    .filter(|hours| hours.is_finite() && *hours > 0.0)
                    .context("session_hours must be a positive number of hours")
            })
            .transpose()?;
        let reason = self
            .args
            .get("reason")
            .map(|_| {
                self.string("reason").map(|reason| {
                    let reason = reason.trim();
                    let lines = reason.lines().take(2).collect::<Vec<_>>().join("\n");
                    lines.chars().take(300).collect::<String>()
                })
            })
            .transpose()?
            .filter(|reason| !reason.is_empty());
        let ask = action_cost::Ask {
            session_hours,
            reasoned: reason.is_some(),
        };
        Ok((ask, reason))
    }
}

/// Runs a tool call under the leader's mail rule. With unread mail, every tool except readmail
/// and job_cancel returns the mail instead of running, which counts as reading it. Mail only
/// saying provisional results are ready is informational: the call runs and the mail comes
/// back beside its reply for the caller to mark read after writing it. Called agents
/// (ROOMIA_ROLE set, as human_command checks) are not the leader and are not blocked.
pub(super) fn gated_call(
    room: &Room,
    params: &Value,
    connection: &Connection,
    write: &impl Fn(Option<Value>),
) -> (Result<Value>, Option<leader_mail::Provisional>) {
    let run = || call_tool(room, params, connection, write);
    // A malformed call is left to `call_tool` to refuse, with the mail untouched.
    let gated = params["name"].as_str().filter(|name| {
        !matches!(*name, "readmail" | "job_cancel")
            && params.get("arguments").is_none_or(Value::is_object)
            && env::var_os("ROOMIA_ROLE").is_none()
            && env::var("ROOMIA_MAIL_GATE").as_deref() != Ok("off")
    });
    let Some(name) = gated.filter(|_| leader_mail::has_unread(room.path())) else {
        return (run(), None);
    };
    if let Ok(Some(mail)) = leader_mail::peek_provisional(room.path()) {
        return (run(), Some(mail));
    }
    let refusal = leader_mail::read_text(room.path()).map(|mail| {
        Value::String(format!(
            "Your call to {name} was not run because you had unread mail. \
             Read it above, then call again.\n{mail}"
        ))
    });
    (refusal, None)
}

pub(super) fn call_tool(
    room: &Room,
    params: &Value,
    connection: &Connection,
    write: &impl Fn(Option<Value>),
) -> Result<Value> {
    let name = params["name"].as_str().context("expected a tool name")?;
    let empty = json!({});
    let args = params.get("arguments").unwrap_or(&empty);
    ensure!(args.is_object(), "arguments must be an object");
    let cx = &ToolContext {
        room,
        args,
        connection,
        write,
    };

    if name == "job_continue" {
        // One door (C11): continuing is a call_agent call with `continue` set to the job.
        let (id, brief) = Jobs::new(room).continuation(&cx.job()?)?;
        let mut call = args.as_object().cloned().unwrap_or_default();
        call.remove("id");
        let extra = call
            .remove("task")
            .and_then(|task| task.as_str().map(str::trim).map(str::to_owned))
            .filter(|task| !task.is_empty());
        let task = match extra {
            Some(extra) => format!("{brief}\n\n{extra}"),
            None => brief,
        };
        call.insert("agent".into(), "auto".into());
        call.insert("continue".into(), id.clone().into());
        call.insert("task".into(), task.into());
        call.entry("plan").or_insert_with(|| "none".into());
        call.entry("reason")
            .or_insert_with(|| format!("follow-up: {id}").into());
        let params = json!({"name": "call_agent", "arguments": call});
        return call_tool(room, &params, connection, write);
    }
    match name {
        "room_status" => {
            let compact = cx.flag("compact")?;
            let n = match args.get("n") {
                Some(n) => n
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
                    .context("n must be a non-negative integer")?,
                None => DEFAULT_MINUTES,
            };
            let sections = parse_status_sections(args.get("sections"))?;
            connection.ensure_trust(room, write)?;
            room_status(room, compact, n, sections.as_deref())
        }
        "call_agent" => tool_call_agent(cx),
        "backlog_approve" => tool_backlog_approve(cx),
        "cost" => {
            use crate::cost::{By, table};
            use clap::ValueEnum;
            let since = args
                .get("since")
                .map(|_| parse_duration(cx.string("since")?))
                .transpose()?;
            let by = args
                .get("by")
                .map(|_| By::from_str(cx.string("by")?, false).map_err(anyhow::Error::msg))
                .transpose()?
                .unwrap_or(By::Job);
            Ok(table(room, since, by)?.into())
        }
        "gemini_handoff" => {
            can_delegate()?;
            Ok(json!(handoff::gemini(room, cx.string("task")?)?))
        }
        "job_status" => Jobs::new(room).poll_status(
            args.get("id").map(|_| cx.job()).transpose()?.as_deref(),
            RoomPolicy::load(room.path())?.progress_chars,
            &mut lock(&connection.polls),
        ),
        "job_result" => {
            let full = cx.flag("full")?;
            let result = Jobs::new(room).peek_result_with_note(
                &cx.job()?,
                args.get("note").map(|_| cx.string("note")).transpose()?,
            );
            job_reply(result, full)
        }
        "job_review_diff" => {
            human_command()?;
            Jobs::new(room).show_diff(room, &cx.job()?)
        }
        "job_mark_reviewed" => {
            human_command()?;
            Jobs::new(room).mark_reviewed(room, &cx.job()?, Reviewer::Leader, cx.string("receipt")?)
        }
        "job_review_approve" => {
            human_command()?;
            // The merge runs in a process of its own, so neither a client timeout nor a server
            // restart touches it (#326).
            Jobs::new(room).hand_off_approval(
                room,
                &cx.job()?,
                cx.string("receipt")?,
                cx.string("reason")?,
            )
        }
        "job_review_send_back" => {
            human_command()?;
            roomia_core::adapter::hand_off_send_back(room, &cx.job()?, cx.string("note")?)
        }
        "job_review_reject" => {
            human_command()?;
            Jobs::new(room).reject_review(room, &cx.job()?, cx.string("reason")?)
        }
        "job_cancel" => Jobs::new(room).cancel(&cx.job()?),
        "job_salvage" => {
            human_command()?;
            calls::salvage(room, &cx.job()?)
        }
        "merge_close" => {
            human_command()?;
            calls::close_merge(room, &cx.job()?, cx.string("reason")?)
        }
        "merge_ack" => {
            human_command()?;
            let fixed = args.get("job").map(job_selector).transpose()?;
            calls::acknowledge_outside(room, &cx.job()?, cx.string("note")?, fixed.as_deref())
        }
        "inbox" => {
            human_command()?;
            let limit = match args.get("limit") {
                Some(value) => value
                    .as_u64()
                    .filter(|limit| (1..=MAX_INBOX_EVENTS).contains(limit))
                    .with_context(|| {
                        format!("limit must be an integer from 1 to {MAX_INBOX_EVENTS}")
                    })?,
                None => DEFAULT_INBOX_EVENTS,
            };
            let mut reply = inbox_reply(Jobs::new(room).inbox(true)?, limit as usize)?;
            reply["mail"] = json!(leader_mail::watermark(room.path())?);
            Ok(reply)
        }
        "readmail" => {
            human_command()?;
            ensure!(
                args.as_object().is_some_and(|args| args.is_empty()),
                "readmail takes no arguments"
            );
            Ok(Value::String(leader_mail::read_text(room.path())?))
        }
        "awaitmail" => {
            human_command()?;
            ensure!(
                args.as_object().is_some_and(|args| args.is_empty()),
                "awaitmail takes no arguments"
            );
            match leader_mail::listen(room.path(), WAIT_TIMEOUT)? {
                Listen::Mail(number) => Ok(Value::String(format!("mail {number}"))),
                Listen::Timeout => Ok(Value::String("no mail".into())),
                Listen::Busy => bail!("another mail waiter is already listening"),
            }
        }
        "meeting_answer" => {
            human_command()?;
            // Some clients send an object argument as its JSON text.
            let answer = match &args["answer"] {
                Value::String(text) => text.clone(),
                object @ Value::Object(_) => object.to_string(),
                _ => bail!("answer must be a JSON object"),
            };
            let request = cx.string("request")?;
            Ok(Value::String(crate::meeting::answer(
                room, request, &answer,
            )?))
        }
        "job_dismiss" => {
            human_command()?;
            let mut result = Jobs::new(room).dismiss(&cx.job()?)?;
            let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
            let effective = StatuslineConfig::load(home.as_deref(), room.path()).leader_dismiss;
            result["effective"] = effective.into();
            if !effective {
                result["note"] = "Dismissed from unread results. Set dismiss = \"leader\" under \
                    [statusline] in room.toml to remove the job line immediately."
                    .into();
            }
            Ok(result)
        }
        "handoff_done" => tool_handoff_done(cx),
        "route" => tool_route(cx),
        "plan" => tool_plan(cx),
        "plan_dispatch" => tool_plan_dispatch(cx),
        "agent_lesson" => lesson_log::add(
            room,
            cx.string("agent")?,
            cx.string("lesson")?,
            args.get("job").map(|_| cx.string("job")).transpose()?,
        ),
        "agent_lesson_review" => Ok(serde_json::to_value(lesson_log::review(
            room,
            cx.string("agent")?,
        )?)?),
        "agent_manual" => {
            let agent = args.get("agent").map(|_| cx.string("agent")).transpose()?;
            let card = manual::read(room, agent)?;
            if let Some(agent) = agent
                && !connection.called_agent
            {
                let text = card["card"].as_str().unwrap_or_default();
                let hash = roomia_core::card_reads::hash_card(text);
                let _ = roomia_core::card_reads::record(
                    room.path(),
                    &connection.session,
                    [(agent, hash.as_str())],
                    Utc::now(),
                );
            }
            Ok(card)
        }
        "quota" => tool_quota(cx),
        "append_minutes" => {
            ensure!(
                env::var_os("ROOMIA_ROLE").is_none()
                    || env::var("ROOMIA_ROOM_WRITES").as_deref() == Ok("1"),
                "the current role does not allow room writes"
            );
            let author = cx.string("author")?;
            ensure!(
                !author.contains(['\r', '\n']),
                "author must be on a single line"
            );
            room.append_minutes(author, cx.string("text")?)?;
            Ok(json!({"ok": true}))
        }
        "write_board" => {
            ensure!(
                env::var_os("ROOMIA_ROLE").is_none()
                    || env::var("ROOMIA_ROOM_WRITES").as_deref() == Ok("1"),
                "the current role does not allow room writes"
            );
            room.write_board(cx.string("text")?)?;
            Ok(json!({"ok": true}))
        }
        "open_command" => Ok(json!(open_command(cx.string("agent")?, room)?)),
        "profile_change" => tool_profile_change(cx),
        "session_note" => tool_session_note(cx),
        "vault_find" => Ok(json!(vault::find(room, cx.string("term")?)?)),
        "vault_log" => tool_vault_log(cx),
        _ => bail!("Unknown tool: {name}"),
    }
}
