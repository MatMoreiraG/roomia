use super::Config;
use crate::call_policy::Notes;
use crate::call_policy::PromptOptions;
use crate::call_policy::ReportForm;
use crate::call_policy::RoomPolicy;
use crate::jobs::PromptPart;
use crate::room::Room;
use crate::test_runner;
use crate::vault::Vault;
use anyhow::Result;
use std::borrow::Cow;
use std::path::Path;
use std::path::PathBuf;

pub(super) const JOB_FACTS: &str = "
Optionally append up to 5 facts about code you changed that save the next agent a search or mistake. Omit if none. For each, give two lines without copying source:
@@claim One sentence of at most 300 characters.
@@quote path/to/file 12-15";

/// The report this call's final reply should be, or `None` when the prompt keeps the old
/// verification line and footer: the call passed `report: false` (`--no-report`), the room has
/// no vault to file it in, or room.toml sets `[vault] report = false`.
pub(super) fn report_form(
    config: &Config,
    policy: &RoomPolicy,
    vault: &Vault,
) -> Option<ReportForm> {
    (config.prompt.report && vault.exists() && vault.report())
        .then(|| policy.report_form(config.estimate))
}

pub(super) fn record_prompt_append(
    parts: &mut Vec<PromptPart>,
    start: usize,
    prompt: &str,
    name: &str,
    author: &str,
) {
    let end = prompt.len();
    if end > start {
        parts.push(PromptPart {
            name: name.into(),
            author: author.into(),
            start: start as u64,
            end: end as u64,
        });
    }
}

pub(super) fn prepend_prompt_part(
    parts: &mut Vec<PromptPart>,
    prefix_len: usize,
    name: &str,
    author: &str,
) {
    for part in parts.iter_mut() {
        part.start += prefix_len as u64;
        part.end += prefix_len as u64;
    }
    parts.insert(
        0,
        PromptPart {
            name: name.into(),
            author: author.into(),
            start: 0,
            end: prefix_len as u64,
        },
    );
}

/// The most tokens the gate-commands block of one prompt takes, header included.
const GATE_TOKENS: u64 = 480;

/// The checks the merge queue's gate runs on a job's work, as a prompt block, so the agent
/// knows they run automatically and does not run them itself. The commands are the same plan
/// the gate resolves ([`test_runner::plan_with_closure`], as in `check::run` and
/// `merge_queue`'s `test`) for `changed`, the paths the call declared it may touch. `None`
/// when the plan is empty — `[tests]` unconfigured or no command for these paths — and the
/// prompt stays as it was. Commands past [`GATE_TOKENS`] are counted, not listed.
pub(super) fn gate_commands_block(
    room: &Room,
    policy: &RoomPolicy,
    checkout: &Path,
    changed: &[PathBuf],
    commands_only: bool,
) -> Option<String> {
    let (cmds, _, _) = test_runner::plan_with_closure(room, &policy.tests, checkout, changed);
    if cmds.is_empty() {
        return None;
    }
    // `commands_only`: the fixed sentence lives in the role instructions (#384), which know
    // the list by its short label.
    let mut block = if commands_only {
        "Merge queue checks:"
    } else {
        "Checks that run automatically when your work lands; the merge queue runs them, so do \
         not run them yourself:"
    }
    .to_owned();
    let mut shown = 0;
    for cmd in &cmds {
        let line = if cmd.folder.as_os_str().is_empty() {
            format!("- `{}`", cmd.command)
        } else {
            format!("- `{}` (in {})", cmd.command, cmd.folder.display())
        };
        let next = format!("{block}\n{line}");
        if crate::contract::prompt_tokens(&next) > GATE_TOKENS {
            break;
        }
        block = next;
        shown += 1;
    }
    let rest = cmds.len() - shown;
    if rest > 0 {
        block.push_str(&format!("\n- …and {rest} more in [tests]"));
    }
    Some(block)
}

/// One-line summary of the call's resolved capabilities, placed at the end of every worker prompt.
pub(super) fn capabilities_footer(
    role: &str,
    writable: bool,
    own_checkout: bool,
    report: bool,
) -> String {
    let scope = if writable { "writable" } else { "read-only" };
    let checkout = if own_checkout { "own" } else { "shared" };
    let report = if report { "on" } else { "off" };
    format!(
        "Role {role}. Scope {scope}. Checkout {checkout}. Report {report}. If already satisfied, say so and stop without changes."
    )
}

pub(super) fn workspace_prompt<'a>(
    room: &Room,
    prompt: &'a str,
    options: PromptOptions,
    notes_path: Option<&Path>,
    report: bool,
    unverified_line: bool,
) -> Result<Cow<'a, str>> {
    let mut prompt = Cow::Borrowed(prompt);
    match options.notes {
        Notes::Pointer => {
            let workspace = room.workspace();
            let notes = notes_path.map(|path| workspace.join(path)).or_else(|| {
                ["NOTES.md", "crates/NOTES.md", "AGENTS.md"]
                    .into_iter()
                    .map(|path| workspace.join(path))
                    .find(|path| path.is_file())
            });
            let notes = notes
                .filter(|path| path.is_file())
                .map_or_else(String::new, |path| {
                    format!("{} for project notes, ", path.display())
                });
            prompt.to_mut().push_str(&format!(
                "\n\nSee {notes}{} for the board and {} for minutes. Only reports the task asks for go in {}; project files stay at their own paths.",
                room.path().join("board.md").display(),
                room.path().join("minutes.md").display(),
                room.deliverables().display(),
            ));
        }
        Notes::Brief => {
            let board = room.read_board()?;
            let mut include = false;
            for line in board.lines() {
                if let Some(title) = line.strip_prefix("## ") {
                    let title = title.split_once(" (").map_or(title, |(name, _)| name);
                    include = matches!(title.trim(), "Now" | "Decisions");
                    if include {
                        prompt.to_mut().push('\n');
                    }
                } else if line.starts_with("# ") {
                    include = false;
                }
                if include {
                    prompt.to_mut().push('\n');
                    prompt.to_mut().push_str(line);
                }
            }
        }
        Notes::None => {}
    }
    // With the report on, the report suffix (added after the vault pointers) asks for both.
    if report {
        return Ok(prompt);
    }
    // The built-in role instructions already say never to claim a check that was not run.
    if unverified_line && (options.notes != Notes::None || options.reply_lines > 0) {
        prompt.to_mut().push_str(
            "\n\nIf you cannot run a verification step requested in the task, name it in your reply and say what blocked it.",
        );
    }
    if options.reply_lines > 0 {
        prompt.to_mut().push_str(&format!(
            "\n\nReply in at most {} lines; put details in files.",
            options.reply_lines,
        ));
    }
    Ok(prompt)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::adapter::test_support::*;
    use crate::adapter::{Usage, call, turn};
    use crate::jobs::Jobs;
    use crate::merge_queue;
    use crate::worker_folders;
    use crate::worker_folders::WorkerCall;
    use anyhow::Context;
    use std::fs;

    #[test]
    fn prompt_appends_the_selected_notes_and_reply_budget() -> Result<()> {
        let dir = crate::canonical_tempdir()?;
        let room_path = dir.path().join("room");
        let room = Room::init_with_workspace(&room_path, Some(dir.path()))?;
        room.write_board(
            "# Board\n\n## Now (today)\nCurrent work.\n### Detail\nMore.\n\n## Next\nLater.\n\n## Decisions\nAgreed.\n\n## Rules\nOther.\n",
        )?;
        let default = |notes| {
            workspace_prompt(
                &room,
                "Do the task",
                PromptOptions::default(),
                notes,
                false,
                true,
            )
        };
        assert!(!default(None)?.contains("for project notes"));
        fs::write(dir.path().join("AGENTS.md"), "")?;
        assert!(default(None)?.contains("AGENTS.md for project notes"));
        fs::create_dir(dir.path().join("crates"))?;
        fs::write(dir.path().join("crates/NOTES.md"), "")?;
        let pointer = default(None)?;
        assert!(pointer.starts_with("Do the task\n\n"));
        // #390: the notes line must not send project files to `deliverables/`.
        assert!(pointer.contains("project files stay at their own paths"));
        let line = pointer.lines().nth(2).unwrap();
        for path in [
            dir.path().join("crates/NOTES.md"),
            room.path().join("board.md"),
            room.path().join("minutes.md"),
        ] {
            assert!(line.contains(path.to_str().unwrap()));
        }
        assert!(pointer.ends_with("Reply in at most 5 lines; put details in files."));
        assert!(pointer.contains("name it in your reply and say what blocked it."));
        assert!(!pointer.contains("Current work."));
        fs::write(dir.path().join("NOTES.md"), "")?;
        assert!(!default(None)?.contains("crates/NOTES.md"));
        assert!(default(Some(Path::new("AGENTS.md")))?.contains("AGENTS.md for project notes"));
        let brief = workspace_prompt(
            &room,
            "Do the task",
            PromptOptions {
                notes: Notes::Brief,
                reply_lines: 2,
                report: true,
            },
            None,
            false,
            true,
        )?;
        assert!(brief.contains("## Now (today)\nCurrent work.\n### Detail\nMore."));
        assert!(brief.contains("## Decisions\nAgreed."));
        assert!(!brief.contains("Later."));
        assert!(!brief.contains("Other."));
        assert!(brief.ends_with("Reply in at most 2 lines; put details in files."));
        let none = workspace_prompt(
            &room,
            "Do the task",
            PromptOptions {
                notes: Notes::None,
                reply_lines: 0,
                report: true,
            },
            None,
            false,
            true,
        )?;
        assert_eq!(none, "Do the task");
        Ok(())
    }

    /// One call through `call` with a fake agent that replies `reply`. Returns the prompt it got,
    /// with the temporary directory shown as `$TMP`, and the job's session note if one was filed.
    fn fake_call(
        vault: bool,
        room_toml: &str,
        prompt: PromptOptions,
        estimate: Option<f64>,
        reply: &str,
    ) -> Result<(String, Option<String>)> {
        // No workspace repository: the shared checkout needs none and the call stays simple.
        let temp = crate::canonical_tempdir()?;
        let room = Room::init(temp.path().join(".roomia"))?;
        fs::write(room.path().join("room.toml"), room_toml)?;
        let workspace = room.workspace();
        if vault {
            Vault::init(room.path(), &workspace)?;
        }
        let config = Config {
            home: temp.path().to_path_buf(),
            worktree: Some(false),
            estimate,
            prompt,
            ..Config::default()
        };
        let mut seen = String::new();
        call(
            "codex",
            &room,
            &config,
            "Do the task",
            |_, _, _, _, prompt| {
                seen = prompt.to_owned();
                turn(Some("sess-report"), Some(reply), Usage::default())
            },
        )?;
        let notes = room.path().join("vault/sessions");
        let note = fs::read_dir(&notes)
            .ok()
            .and_then(|mut months| months.next())
            .and_then(|month| fs::read_dir(month.ok()?.path()).ok()?.next())
            .map(|note| fs::read_to_string(note?.path()))
            .transpose()?;
        let tmp = temp.path().to_str().context("temp path")?;
        Ok((seen.replace(tmp, "$TMP"), note))
    }

    /// Everything the prompt adds after the task and the notes line.
    /// The prompt after its file pointers, with `/` for the separators of the paths in it.
    fn ending(prompt: &str) -> String {
        let notes = prompt
            .find(" for minutes. Only reports the task asks for go in ")
            .unwrap();
        let rest = &prompt[notes..];
        rest[rest.find("\n\n").map_or(rest.len(), |end| end + 2)..].replace('\\', "/")
    }

    const FULL_REPORT: &str = "Done: changed `a.rs` to fix the parser.\nLeft: nothing\n";

    #[test]
    fn report_suffix_replaces_the_draft_line_and_footer() -> Result<()> {
        let room_toml = "[calls]\nreport_after_minutes = 5\n";
        let reply_lines = |lines| PromptOptions {
            reply_lines: lines,
            ..PromptOptions::default()
        };

        // Long form: an estimate at or past `report_after_minutes`. `{n}` is reply_lines + 3.
        let (long, note) = fake_call(true, room_toml, reply_lines(5), Some(10.0), FULL_REPORT)?;
        let cap_on = "Role junior. Scope writable. Checkout shared. Report on. If already satisfied, say so and stop without changes.";
        assert_eq!(
            ending(&long),
            format!(
                "Your final reply is your report. Roomia files it as this job's note in the project log, and the leader reads it. If the task asks for an answer in a set format, give that answer first, then the report. Write plain sentences, at most 8 lines, and leave out a label with nothing under it. Name files, commands and concepts exactly as in the code; roomia links them.\n\
                 Done: what you changed or found, and why. Name each file.\n\
                 Went wrong: errors, dead ends, your own mistakes, and any verification step you could not run, with what blocked it.\n\
                 Learned: one line per fact the code does not show, as `name: fact`. If a vault note is wrong, `name: wrong: what is true`.\n\
                 Decisions: a choice you made and the alternative you rejected.\n\
                 Left: what is unfinished or should be checked; \"nothing\" if nothing.{JOB_FACTS}\n\n\
                 {cap_on}"
            ),
            "{long}"
        );
        // A fake agent's report gives a `report: full` session note.
        let note = note.context("session note")?;
        assert_eq!(
            crate::vault::note::Note::parse(&note).field("report"),
            Some("full"),
            "{note}"
        );
        // With reply_lines = 0 the sentence about at most {n} lines is dropped.
        let (unbounded, _) = fake_call(true, room_toml, reply_lines(0), Some(10.0), "x")?;
        assert!(
            ending(&unbounded).starts_with(
                "Your final reply is your report. Roomia files it as this job's note in the project log, and the leader reads it. If the task asks for an answer in a set format, give that answer first, then the report. Write plain sentences, and leave out a label"
            ),
            "{unbounded}"
        );

        // Short form: an estimate under `report_after_minutes`, or none.
        for estimate in [Some(4.9), None] {
            let (short, _) = fake_call(true, room_toml, reply_lines(5), estimate, "x")?;
            assert_eq!(
                ending(&short),
                format!(
                    "Your final reply is your report, in two lines: `Done: ...` and `Left: ...` (\"nothing\" is fine). Add `Went wrong:` or `Learned: name: fact` only if there is one. If the task asks for an answer in a set format, give it first.{JOB_FACTS}\n\n\
                     {cap_on}"
                ),
                "{short}"
            );
        }

        // Neither form keeps the Draft line, the verification line or the footer.
        for prompt in [&long, &unbounded] {
            assert!(!prompt.contains("Draft: "), "{prompt}");
            assert!(!prompt.contains("verification step requested"), "{prompt}");
            assert!(!prompt.contains("Reply in at most"), "{prompt}");
        }
        Ok(())
    }

    #[test]
    fn report_off_keeps_the_draft_line_and_footer() -> Result<()> {
        let cap_off = "Role junior. Scope writable. Checkout shared. Report off. If already satisfied, say so and stop without changes.";
        let old = |draft: &str| {
            format!(
                "If you cannot run a verification step requested in the task, name it in your reply and say what blocked it.\n\n\
                 Reply in at most 5 lines; put details in files.{draft}\n\n\
                 {cap_off}"
            )
        };
        let draft = |id: &str| {
            format!(
                "\n\nDraft: $TMP/.roomia/vault/.drafts/{id}/note.md (fill only if you learned something; empty is normal)"
            )
        };
        let job_id = |note: &Option<String>| -> Result<String> {
            let note = note.as_deref().context("session note")?;
            Ok(crate::vault::note::Note::parse(note)
                .field("job")
                .context("job field")?
                .to_owned())
        };

        // `report: false` (`call_agent` `report`, `roomia call --no-report`).
        let off = PromptOptions {
            report: false,
            ..PromptOptions::default()
        };
        let (prompt, note) = fake_call(true, "", off, None, FULL_REPORT)?;
        assert_eq!(ending(&prompt), old(&draft(&job_id(&note)?)), "{prompt}");
        let note = note.unwrap();
        assert_eq!(
            crate::vault::note::Note::parse(&note).field("report"),
            Some("off"),
            "{note}"
        );

        // `[vault] report = false` in room.toml.
        let (prompt, note) = fake_call(
            true,
            "[vault]\nreport = false\n",
            PromptOptions::default(),
            None,
            FULL_REPORT,
        )?;
        assert_eq!(ending(&prompt), old(&draft(&job_id(&note)?)), "{prompt}");

        // A room without a vault: nothing files the report, so the prompt is today's.
        let (prompt, note) = fake_call(false, "", PromptOptions::default(), None, FULL_REPORT)?;
        assert_eq!(ending(&prompt), old(""), "{prompt}");
        assert!(note.is_none());
        Ok(())
    }

    #[test]
    fn worker_prompt_ends_with_resolved_capabilities_footer() -> Result<()> {
        // Junior read-only shared call with report off.
        let temp = crate::canonical_tempdir()?;
        let room = Room::init(temp.path().join(".roomia"))?;
        let junior = Config {
            home: temp.path().to_path_buf(),
            role: Some("junior".into()),
            read_only: true,
            worktree: Some(false),
            prompt: PromptOptions {
                report: false,
                ..PromptOptions::default()
            },
            ..Config::default()
        };
        let mut seen = String::new();
        call("codex", &room, &junior, "Inspect", |_, _, _, _, prompt| {
            seen = prompt.to_owned();
            turn(Some("sess-ro"), Some("ok"), Usage::default())
        })?;
        assert!(
            seen.ends_with(
                "\n\nRole junior. Scope read-only. Checkout shared. Report off. If already satisfied, say so and stop without changes."
            ),
            "{seen}"
        );
        assert!(!seen.contains("This call is read-only."), "{seen}");

        // Senior is switched off by default outside Linux, so the senior half runs only there.
        if !cfg!(target_os = "linux") {
            return Ok(());
        }
        // Senior writable own-checkout call with report on.
        let (temp, room, project) = git_room()?;
        Vault::init(room.path(), &project)?;
        let senior = Config {
            role: Some("senior".into()),
            role_approved: true,
            ..checkout_config(&temp)
        };
        let mut seen = String::new();
        call(
            "codex",
            &room,
            &senior,
            "Implement",
            |_, _, _, _, prompt| {
                seen = prompt.to_owned();
                turn(Some("sess-sr"), Some(FULL_REPORT), Usage::default())
            },
        )?;
        assert!(
            seen.ends_with(
                "\n\nRole senior. Scope writable. Checkout own. Report on. If already satisfied, say so and stop without changes."
            ),
            "{seen}"
        );
        assert!(
            seen.contains("This checkout is reserved for your chair."),
            "{seen}"
        );
        assert!(seen.contains("Your final reply is your report"), "{seen}");
        Ok(())
    }

    /// #384: with the built-in role instructions the prompt keeps only what changes per job —
    /// the gate's commands, the report form — while a custom instructions file keeps the fixed
    /// parts, so a replaced role file is not left without the report format the vault parses.
    #[test]
    fn built_in_role_instructions_replace_the_fixed_prompt_parts() -> Result<()> {
        let (temp, room, project) = git_room()?;
        fs::write(
            room.path().join("room.toml"),
            "[tests]\ncommand = \"cargo test --workspace\"\n",
        )?;
        Vault::init(room.path(), &project)?;
        let instructions = temp.path().join("instructions.md");
        fs::write(
            &instructions,
            worker_folders::built_in("junior").context("built-in")?,
        )?;
        let worker = || {
            Some(WorkerCall {
                instructions: Some(instructions.clone()),
                ..WorkerCall::default()
            })
        };
        let mut seen = String::new();
        call(
            "codex",
            &room,
            &Config {
                worker: worker(),
                ..checkout_config(&temp)
            },
            "Implement",
            |_, _, _, _, prompt| {
                seen = prompt.to_owned();
                turn(Some("sess-bi"), Some(FULL_REPORT), Usage::default())
            },
        )?;
        assert!(
            !seen.contains("This checkout is reserved for your chair."),
            "{seen}"
        );
        assert!(!seen.contains("Checks that run automatically"), "{seen}");
        assert!(
            seen.contains("Merge queue checks:\n- `cargo test --workspace`"),
            "{seen}"
        );
        assert!(!seen.contains("Your final reply is your report"), "{seen}");
        assert!(!seen.contains(JOB_FACTS), "{seen}");
        assert!(!seen.contains("verification step requested"), "{seen}");
        assert!(seen.contains("Report form: short."), "{seen}");

        // A replaced role file keeps the fixed parts.
        fs::write(&instructions, "Be brief.")?;
        let mut seen = String::new();
        call(
            "codex",
            &room,
            &Config {
                worker: worker(),
                ..checkout_config(&temp)
            },
            "Implement",
            |_, _, _, _, prompt| {
                seen = prompt.to_owned();
                turn(Some("sess-custom"), Some(FULL_REPORT), Usage::default())
            },
        )?;
        assert!(
            seen.contains("This checkout is reserved for your chair."),
            "{seen}"
        );
        assert!(seen.contains("Checks that run automatically"), "{seen}");
        assert!(seen.contains("Your final reply is your report"), "{seen}");
        assert!(seen.contains(JOB_FACTS), "{seen}");

        // Report off: the built-in instructions also cover the verification line.
        fs::write(
            room.path().join("room.toml"),
            "[tests]\ncommand = \"cargo test --workspace\"\n[vault]\nreport = false\n",
        )?;
        fs::write(
            &instructions,
            worker_folders::built_in("junior").context("built-in")?,
        )?;
        let mut seen = String::new();
        call(
            "codex",
            &room,
            &Config {
                worker: worker(),
                ..checkout_config(&temp)
            },
            "Implement",
            |_, _, _, _, prompt| {
                seen = prompt.to_owned();
                turn(Some("sess-bi-off"), Some("ok"), Usage::default())
            },
        )?;
        assert!(!seen.contains("verification step requested"), "{seen}");
        assert!(seen.contains("Reply in at most"), "{seen}");
        Ok(())
    }

    const CLAIMED: &str = "pub fn hold_lock() {\n    let first = open();\n    wait(first);\n}\n";

    /// Stores a claim on line 2 of `file`.
    fn claim_line(vault: &Vault, text: &str, file: &str) -> Result<()> {
        let actor = crate::vault::NoteActor::Agent {
            writer: "claude2",
            job: "j4x9z",
        };
        let evidence = vault.quote(file, 2, 2)?;
        vault.file_claim(actor, text, vec![evidence])?;
        Ok(())
    }

    /// The prompt of a call about `src/lock.rs` in a room with the wiki off and, if asked, one
    /// claim on `claimed`.
    fn prompt_with_claim(claimed: Option<&str>) -> Result<String> {
        let temp = crate::canonical_tempdir()?;
        let room = Room::init(temp.path().join(".roomia"))?;
        fs::write(room.path().join("room.toml"), "[vault]\nwiki = false\n")?;
        let workspace = room.workspace();
        let vault = Vault::init(room.path(), &workspace)?;
        fs::create_dir(workspace.join("src"))?;
        fs::write(workspace.join("src/lock.rs"), CLAIMED)?;
        fs::write(workspace.join("src/other.rs"), CLAIMED)?;
        if let Some(file) = claimed {
            claim_line(&vault, "Opening comes first", file)?;
        }
        let config = Config {
            home: temp.path().to_path_buf(),
            worktree: Some(false),
            ..Config::default()
        };
        let mut seen = String::new();
        call(
            "codex",
            &room,
            &config,
            "Fix src/lock.rs",
            |_, _, _, _, prompt| {
                seen = prompt.to_owned();
                turn(Some("sess-facts"), Some("ok"), Usage::default())
            },
        )?;
        let tmp = temp.path().to_str().context("temp path")?;
        Ok(seen.replace(tmp, "$TMP"))
    }

    #[test]
    fn facts_join_the_prompt_and_no_facts_leave_it_byte_identical() -> Result<()> {
        let block = "\n\nFacts about this code, checked against your checkout:\n\
                     - Opening comes first (src/lock.rs:2)";
        let without = prompt_with_claim(None)?;
        // A claim the task does not touch adds nothing.
        assert_eq!(prompt_with_claim(Some("src/other.rs"))?, without);
        let with = prompt_with_claim(Some("src/lock.rs"))?;
        assert!(with.contains(block), "{with}");
        assert_eq!(with.replacen(block, "", 1), without);
        Ok(())
    }

    #[test]
    fn landed_report_teaches_the_next_call_with_wiki_off() -> Result<()> {
        let (temp, room, project) = git_room()?;
        fs::write(room.path().join("room.toml"), "[vault]\nwiki = false\n")?;
        git_out(&project, &["mv", "seed", "lock.rs"])?;
        git_out(
            &project,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@localhost",
                "commit",
                "-qm",
                "lock",
            ],
        )?;
        let vault = Vault::init(room.path(), &project)?;
        let config = checkout_config(&temp);
        let reply = "Done: changed lock.rs.\nLeft: nothing\n@@claim Opening comes first.\n@@quote lock.rs 2-2\n@@claim Bad range.\n@@quote lock.rs 99-100";
        let first = call(
            "codex",
            &room,
            &config,
            "Fix lock.rs",
            |checkout, _, _, _, prompt| {
                assert!(prompt.contains(JOB_FACTS));
                fs::write(checkout.workspace().join("lock.rs"), CLAIMED)?;
                turn(Some("sess-write"), Some(reply), Usage::default())
            },
        )?;
        assert_eq!(first.text, reply);
        // A synchronous call declares no paths, so its edit waits for leader review.
        let pending = only_job(&room)?;
        let id = pending["id"].as_str().context("job id")?;
        let review = Jobs::new(&room).review_diff(&room, id)?;
        assert!(
            review["diff"]
                .as_str()
                .is_some_and(|diff| diff.contains("hold_lock"))
        );
        assert!(vault.claims()?.claims.is_empty());
        let receipt = review["receipt"].as_str().context("review receipt")?;
        let approved = merge_queue::approve_review(&room, id, receipt, "Checked hold_lock")?;
        assert_eq!(
            fs::read_to_string(project.join("lock.rs"))?,
            CLAIMED,
            "{approved}"
        );
        let job = only_job(&room)?;
        assert!(
            job["warnings"]
                .to_string()
                .contains("cannot quote 99 to 100"),
            "{job}"
        );
        let claims = vault.claims()?.claims;
        assert_eq!(claims.len(), 1);
        assert_eq!(claims[0].writer, "codex");
        assert_eq!(claims[0].job.as_deref(), job["id"].as_str());
        call(
            "codex",
            &room,
            &config,
            "Review lock.rs",
            |_, _, _, _, prompt| {
                assert!(
                    prompt.contains("Opening comes first. (lock.rs:2)"),
                    "{prompt}"
                );
                assert!(!prompt.contains("Bad range. (lock.rs:"));
                turn(Some("sess-read"), Some(FULL_REPORT), Usage::default())
            },
        )?;
        Ok(())
    }

    #[test]
    fn facts_are_checked_in_the_jobs_own_checkout() -> Result<()> {
        let (temp, room, project) = git_room()?;
        let vault = Vault::init(room.path(), &project)?;
        fs::create_dir(project.join("src"))?;
        fs::write(project.join("src/lock.rs"), CLAIMED)?;
        git_out(&project, &["add", "src/lock.rs"])?;
        git_out(
            &project,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@localhost",
                "commit",
                "-qm",
                "lock",
            ],
        )?;
        // Untracked, so current in the workspace and absent from the job's checkout.
        fs::write(project.join("src/draft.rs"), CLAIMED)?;
        claim_line(&vault, "Opening comes first", "src/lock.rs")?;
        claim_line(&vault, "Only in the workspace", "src/draft.rs")?;

        let mut seen = String::new();
        call(
            "codex",
            &room,
            &checkout_config(&temp),
            "Fix src/lock.rs and src/draft.rs",
            |_, _, _, _, prompt| {
                seen = prompt.to_owned();
                turn(Some("sess-own"), Some("ok"), Usage::default())
            },
        )?;
        assert!(seen.contains("Checkout own."), "{seen}");
        assert!(
            seen.contains("\n- Opening comes first (src/lock.rs:2)"),
            "{seen}"
        );
        assert!(!seen.contains("Only in the workspace"), "{seen}");
        Ok(())
    }

    /// The prompt of a call in a room whose room.toml holds exactly `room_toml`.
    fn prompt_in_room(room_toml: &str) -> Result<String> {
        let temp = crate::canonical_tempdir()?;
        let room = Room::init(temp.path().join(".roomia"))?;
        fs::write(room.path().join("room.toml"), room_toml)?;
        let config = Config {
            home: temp.path().to_path_buf(),
            worktree: Some(false),
            ..Config::default()
        };
        let mut seen = String::new();
        call("codex", &room, &config, "Fix it", |_, _, _, _, prompt| {
            seen = prompt.to_owned();
            turn(Some("sess-gate"), Some("ok"), Usage::default())
        })?;
        Ok(seen)
    }

    #[test]
    fn gate_commands_join_the_prompt_only_when_tests_are_configured() -> Result<()> {
        let configured = "[tests]\ncommand = \"cargo test --workspace\"\n";
        let seen = prompt_in_room(configured)?;
        let block = "Checks that run automatically when your work lands; the merge queue runs \
                     them, so do not run them yourself:\n- `cargo test --workspace`";
        assert!(seen.contains(block), "{seen}");

        // No [tests]: the gate lands without tests, so the prompt stays as it was.
        let seen = prompt_in_room("")?;
        assert!(!seen.contains("Checks that run automatically"), "{seen}");
        Ok(())
    }

    #[test]
    fn gate_commands_match_the_plan_for_the_declared_paths() -> Result<()> {
        let temp = crate::canonical_tempdir()?;
        let room = Room::init(temp.path().join(".roomia"))?;
        fs::write(
            room.path().join("room.toml"),
            "[tests]\ncommand = \"cargo test --workspace\"\n\
             [tests.folders]\n\"crates/app\" = \"cargo test -p app\"\n",
        )?;
        let policy = RoomPolicy::load(room.path())?;
        let checkout = room.workspace();
        // Nothing declared: the plan falls back to the root command, as the gate's does.
        let block = gate_commands_block(&room, &policy, &checkout, &[], false).context("block")?;
        assert_eq!(
            block,
            "Checks that run automatically when your work lands; the merge queue runs them, \
             so do not run them yourself:\n- `cargo test --workspace`"
        );
        // A change under the folder selects its command instead of the root one.
        let block = gate_commands_block(
            &room,
            &policy,
            &checkout,
            &[PathBuf::from("crates/app/src/main.rs")],
            false,
        )
        .context("block")?;
        let folder = Path::new("crates").join("app");
        assert!(
            block.contains(&format!("- `cargo test -p app` (in {})", folder.display())),
            "{block}"
        );
        assert!(!block.contains("cargo test --workspace"), "{block}");
        Ok(())
    }
}
