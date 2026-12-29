use super::*;

#[cfg(target_os = "linux")]
#[test]
fn awaitmail_and_the_cli_share_the_waiter_and_leave_mail_for_readmail() -> Result<()> {
    use std::{
        thread,
        time::{Duration, Instant},
    };

    use roomia_core::{leader_mail, mailbox::Envelope};

    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let mut child = mcp(&room, dir.path())?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());

    writeln!(input, "{}", request(1, "tools/list", json!({})))?;
    let listed = response(&mut output)?;
    assert!(
        listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "awaitmail")
    );

    writeln!(input, "{}", tool(2, "awaitmail", json!({})))?;
    let started = Instant::now();
    while !leader_mail::listening(room.path()) {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "awaitmail did not start"
        );
        thread::sleep(Duration::from_millis(5));
    }
    let busy = cli(&room, dir.path()).args(["mail", "await"]).output()?;
    assert_eq!(busy.status.code(), Some(2));

    let mailbox = leader_mail::open(room.path())?;
    assert_eq!(mailbox.deliver(Envelope::new("A job finished"))?, 1);
    let ready = response(&mut output)?;
    assert_eq!(ready["id"], 2);
    assert_eq!(ready["result"]["isError"], false);
    assert_eq!(content(&ready), "mail 1");
    assert_eq!(mailbox.mark()?, 0);

    let pending = cli(&room, dir.path()).args(["mail", "await"]).output()?;
    assert!(pending.status.success());
    assert_eq!(pending.stdout, b"mail 1\n");
    writeln!(input, "{}", tool(3, "readmail", json!({})))?;
    assert!(content(&response(&mut output)?).contains("A job finished"));
    assert_eq!(mailbox.mark()?, 1);

    writeln!(input, "{}", tool(4, "awaitmail", json!({"extra": true})))?;
    let bad_args = response(&mut output)?;
    assert_eq!(bad_args["result"]["isError"], true);
    assert_eq!(content(&bad_args), "awaitmail takes no arguments");
    drop(input);
    assert!(child.wait()?.success());
    Ok(())
}

#[test]
fn unread_mail_blocks_every_tool_but_readmail_and_job_cancel() -> Result<()> {
    use roomia_core::{leader_mail, mailbox::Envelope};

    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    fs::write(dir.path().join("mail-gate-on"), "")?;
    let mailbox = leader_mail::open(room.path())?;
    assert_eq!(mailbox.deliver(Envelope::new("job a finished"))?, 1);

    // job_cancel is not blocked: it runs and fails on the unknown job, leaving the mail unread.
    let replies = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "job_cancel", json!({"id": "no-such-job"})),
            tool(2, "room_status", json!({"compact": true})),
            tool(3, "readmail", json!({})),
            tool(4, "room_status", json!({"compact": true})),
        ],
        false,
    )?;
    let cancel = &replies[0];
    assert_eq!(cancel["result"]["isError"], true);
    assert!(
        !content(cancel).contains("unread mail"),
        "{}",
        content(cancel)
    );

    // room_status is blocked: the mail comes back with the note, and counts as read.
    let status = &replies[1];
    assert_eq!(status["result"]["isError"], false);
    let text = content(status);
    assert!(
        text.starts_with(
            "Your call to room_status was not run because you had unread mail. \
             Read it above, then call again.\n"
        ),
        "{text}"
    );
    assert!(text.contains("job a finished"), "{text}");
    assert_eq!(mailbox.mark()?, 1);

    // readmail is not blocked either; the mail is already read, so it says `no mail`.
    assert_eq!(content(&replies[2]), "no mail");
    // Afterwards room_status runs normally.
    data(&replies[3]);

    // awaitmail with unread mail returns the mail the same way instead of `mail N`.
    assert_eq!(mailbox.deliver(Envelope::new("job b finished"))?, 2);
    let replies = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "awaitmail", json!({})),
            tool(2, "readmail", json!({})),
        ],
        false,
    )?;
    let awaited = content(&replies[0]);
    assert!(
        awaited.starts_with(
            "Your call to awaitmail was not run because you had unread mail. \
             Read it above, then call again.\n"
        ),
        "{awaited}"
    );
    assert!(awaited.contains("job b finished"), "{awaited}");
    assert_eq!(content(&replies[1]), "no mail");
    Ok(())
}

#[test]
fn provisional_mail_comes_with_the_reply_and_other_mail_still_blocks() -> Result<()> {
    use roomia_core::{leader_mail, mailbox::Envelope};

    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    fs::write(dir.path().join("mail-gate-on"), "")?;
    let mailbox = leader_mail::open(room.path())?;
    let mut provisional = Envelope::new("1 provisional result");
    provisional
        .provisional
        .push("j1 provisional: add docs".into());
    assert_eq!(mailbox.deliver(provisional.clone())?, 1);

    // The call runs, its reply carries the mail, and the mail counts as read.
    let replies = transcript(
        &room,
        dir.path(),
        &[tool(1, "room_status", json!({"compact": true}))],
        false,
    )?;
    let status = data(&replies[0]);
    assert!(status["merge_queue"].is_object(), "{status}");
    assert!(
        status["unread_mail"]
            .as_str()
            .is_some_and(|mail| mail.contains("j1 provisional: add docs")),
        "{status}"
    );
    // The server marks the mail after writing the reply, so it is checked once it has exited.
    assert_eq!(mailbox.mark()?, 1);

    // One finished job among the unread mail keeps the refusal, with all of it.
    assert_eq!(mailbox.deliver(provisional)?, 2);
    let mut finished = Envelope::new("1 job finished");
    finished.jobs.push("j2 finished".into());
    assert_eq!(mailbox.deliver(finished)?, 3);
    let replies = transcript(
        &room,
        dir.path(),
        &[tool(1, "room_status", json!({"compact": true}))],
        false,
    )?;
    let text = content(&replies[0]);
    assert!(
        text.starts_with("Your call to room_status was not run because you had unread mail."),
        "{text}"
    );
    assert!(
        text.contains("j1 provisional") && text.contains("j2 finished"),
        "{text}"
    );
    assert_eq!(mailbox.mark()?, 3);
    Ok(())
}

#[test]
fn inbox_exposes_mail_watermark_and_only_readmail_advances_it() -> Result<()> {
    use roomia_core::{
        leader_mail::{self, Watermark},
        mailbox::Envelope,
    };

    let dir = fixture_dir()?;
    let room = Room::init(dir.path().join("room"))?;
    let mailbox = leader_mail::open(room.path())?;
    assert_eq!(mailbox.deliver(Envelope::new("first finished"))?, 1);
    assert_eq!(mailbox.deliver(Envelope::new("second finished"))?, 2);

    let replies = transcript(
        &room,
        dir.path(),
        &[
            tool(1, "inbox", json!({})),
            tool(2, "readmail", json!({})),
            tool(3, "inbox", json!({})),
            tool(4, "readmail", json!({})),
            tool(5, "inbox", json!({})),
        ],
        false,
    )?;

    assert_eq!(
        data(&replies[0])["mail"],
        json!({"unread": 2, "acknowledged": 0})
    );
    assert!(content(&replies[1]).contains("first finished"));
    assert!(content(&replies[1]).contains("second finished"));
    assert_eq!(
        data(&replies[2])["mail"],
        json!({"unread": null, "acknowledged": 2})
    );
    assert_eq!(content(&replies[3]), "no mail");
    assert_eq!(
        data(&replies[4])["mail"],
        json!({"unread": null, "acknowledged": 2})
    );
    assert_eq!(
        leader_mail::watermark(room.path())?,
        Watermark {
            unread: None,
            acknowledged: 2,
        }
    );
    Ok(())
}

#[test]
fn the_inbox_footer_shows_on_change_and_status_still_shows_the_unread_results() -> Result<()> {
    let dir = fixture_dir()?;
    let home = dir.path();
    let room = Room::init(home.join("room"))?;
    let jobs = roomia_core::jobs::Jobs::new(&room);
    let now = Utc::now();
    let fixture = |task: &str, status: &str, age: i64| -> Result<String> {
        jobs.gemini_handoff(&room, task)?;
        let id = jobs
            .overview()?
            .into_iter()
            .find(|job| job["task"] == task)
            .unwrap()["id"]
            .as_str()
            .unwrap()
            .to_owned();
        let record = room.path().join(format!("jobs/{id}.json"));
        let mut job: Value = serde_json::from_slice(&fs::read(&record)?)?;
        let finished = now - Duration::minutes(age);
        job["status"] = status.into();
        job["agent"] = "codex".into();
        job["handoff"] = false.into();
        job["started"] = json!(finished - Duration::seconds(70));
        job["finished"] = json!(finished);
        job["role"] = "junior".into();
        job["effort"] = "low".into();
        job["model"] = "fixture".into();
        job["estimate"] = 1.0.into();
        if status == "done" {
            job["result"] = json!({"input_tokens":200,"cached_tokens":50,"output_tokens":12});
            fs::write(room.path().join(format!("jobs/{id}.md")), "done")?;
        } else {
            job["error"] = "fixture failed".into();
            job["changes"] = "M src/lib.rs".into();
            fs::write(room.path().join(format!("jobs/{id}.md")), "partial reply")?;
        }
        fs::write(record, serde_json::to_vec(&job)?)?;
        Ok(id)
    };
    let fresh = fixture("fresh", "done", 1)?;
    let old = fixture("old", "done", 8)?;
    let failed = fixture("failed", "failed", 0)?;
    let owed = format!("3 unread ({old},{fresh},{failed}), oldest 8m, 1 failed");
    let bar = || -> Result<String> {
        let mut child = cli(&room, home)
            .args(["statusline", "--no-color"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;
        child.stdin.take().unwrap().write_all(b"{}")?;
        Ok(String::from_utf8(child.wait_with_output()?.stdout)?)
    };
    assert!(bar()?.contains("3 unread"));
    let called_agent = cli(&room, home)
        .env("ROOMIA_ROLE", "junior")
        .args(["job", &old])
        .output()?;
    assert!(called_agent.status.success());
    assert!(!room.path().join("agents/codex.lessons.log").exists());
    let output = cli(&room, home).args(["jobs", "--json"]).output()?;
    assert!(output.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&output.stdout)?["owed"],
        owed
    );
    let mut child = mcp(&room, home)?;
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut call = |id, name, args| -> Result<Value> {
        writeln!(input, "{}", tool(id, name, args))?;
        response(&mut output)
    };
    // The records were written behind Roomia's back, as by an older binary: the first reply
    // logs them, oldest finish first. The footer then returns only when the unread set
    // changes.
    let inbox = format!(
        "3 unread ({old} done, {fresh} done, {failed} failed), oldest 8m, 1 failed, last seq 3. \
         Call inbox."
    );
    assert_eq!(
        data(&call(1, "agent_manual", json!({"agent":"codex"}))?)["inbox"],
        inbox
    );
    let status = data(&call(2, "room_status", json!({"compact":true}))?);
    assert!(status.get("inbox").is_none(), "{status}");
    assert!(status.get("owed").is_none());
    assert!(status.get("board").is_none());
    assert!(!content(&call(3, "cost", json!({}))?).contains("\ninbox: "));
    assert!(!content(&call(4, "missing_tool", json!({}))?).contains("\ninbox: "));
    // A reply that delivers a result leaves it out of its own footer.
    assert_eq!(
        data(&call(5, "job_result", json!({"id":old}))?)["inbox"],
        format!(
            "2 unread ({fresh} done, {failed} failed), oldest 1m, 1 failed, last seq 3. Call inbox."
        )
    );
    for id in [6, 7] {
        let reply = call(id, "job_result", json!({"id":failed}))?;
        assert_eq!(reply["result"]["isError"], false);
        let result = data(&reply);
        assert_eq!(result["status"], "failed");
        assert_eq!(result["error"], "fixture failed");
        assert_eq!(result["changes"], "M src/lib.rs");
        assert_eq!(
            result["partial_reply"],
            json!(room.path().join("jobs").join(format!("{failed}.md")))
        );
        // Reading the failed job changes the set once; reading it again changes nothing.
        if id == 6 {
            assert_eq!(
                result["inbox"],
                format!("1 unread ({fresh} done), oldest 1m, last seq 3. Call inbox.")
            );
        } else {
            assert!(result.get("inbox").is_none(), "{result}");
        }
    }
    assert!(bar()?.contains("1 unread"));
    let status = data(&call(8, "room_status", json!({"compact":true}))?);
    assert!(status.get("inbox").is_none(), "{status}");
    assert_eq!(status["unread_jobs"][0]["id"], fresh);
    let later = fixture("later", "done", 0)?;
    // A new finish brings the footer back, here on a text reply.
    let notice = format!(
        "\ninbox: 2 unread ({fresh} done, {later} done), oldest 1m, last seq 4. Call inbox."
    );
    assert!(content(&call(9, "cost", json!({}))?).ends_with(&notice));
    let delivered = data(&call(10, "inbox", json!({}))?);
    let events: Vec<_> = delivered["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|event| event["job"].clone())
        .collect();
    assert_eq!(events, [json!(fresh), json!(later)]);
    assert_eq!(delivered["already_delivered"], json!([old, failed]));
    assert_eq!(delivered["through_seq"], 4);
    assert!(
        data(&call(11, "agent_manual", json!({"agent":"codex"}))?)
            .get("inbox")
            .is_none()
    );
    // Delivered is not read: both results still count as unread.
    assert!(bar()?.contains("2 unread"));
    drop(input);
    assert!(child.wait()?.success());
    assert!(!room.path().join("agents/codex.lessons.log").exists());
    Ok(())
}
