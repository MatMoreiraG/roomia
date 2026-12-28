//! Terminal forms of things the desktop app does: `roomia update check`, `roomia crash`,
//! `roomia leader stop` and `roomia lead --take-over`. The logic is core's.

use std::{env, path::Path, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Local};
use roomia_core::{
    crash_reports, leaders,
    registry::RoomPaths,
    room::Room,
    settings::SettingsFile,
    updates::{self, Build, Fetch, Outcome},
    wake,
};

use crate::lead;

/// What this binary was built from (`build.rs`).
pub const BUILD: Build = Build {
    version: env!("CARGO_PKG_VERSION"),
    tag: env!("ROOMIA_GIT_TAG"),
    commit: env!("ROOMIA_GIT_COMMIT"),
    date: env!("ROOMIA_GIT_DATE"),
};

/// `roomia update check`: the build, the result and, for a newer release, where to get it. A check
/// that could not run is an error.
pub fn update_report(fetch: &impl Fetch, build: &Build) -> Result<String> {
    let outcome = updates::check(fetch, build);
    if let Outcome::Failed(_) = outcome {
        bail!("{}", crate::plain_line(&outcome.text()));
    }
    let mut lines = vec![build.line(), crate::plain_line(&outcome.text())];
    if let Outcome::Newer(_) = outcome {
        lines.push(match updates::PACKAGE_MANAGER.map(str::trim) {
            Some(name) if !name.is_empty() => updates::update_button_tooltip(Some(name)),
            _ => updates::DOWNLOAD_PAGE_URL.to_owned(),
        });
    }
    Ok(lines.join("\n"))
}

fn reports_dir() -> Result<std::path::PathBuf> {
    crash_reports::reports_dir().context("no user state directory")
}

/// `roomia crash list`: the app's crash reports, newest first.
pub fn crash_list() -> Result<String> {
    let dir = reports_dir()?;
    let reports = crash_reports::list(&dir);
    if reports.is_empty() {
        return Ok(format!("No crash reports in {}.", dir.display()));
    }
    let mut lines: Vec<String> = reports
        .iter()
        .map(|report| {
            format!(
                "{}  {}  {}",
                DateTime::<Local>::from(report.modified).format("%Y-%m-%d %H:%M"),
                report.kind,
                report.name
            )
        })
        .collect();
    lines.push(format!("Folder: {}", dir.display()));
    Ok(lines.join("\n"))
}

/// `roomia crash show [NAME]`: one report as written, the newest without a name. A report holds a
/// stderr tail, so control characters are not passed to the terminal.
pub fn crash_show(name: Option<&str>) -> Result<String> {
    let (report, text) = crash_reports::read(&reports_dir()?, name)?;
    let mut lines = vec![report.path.display().to_string(), String::new()];
    lines.extend(text.lines().map(crate::plain_line));
    Ok(lines.join("\n"))
}

fn running(room: &Room) -> Result<Vec<leaders::Found>> {
    let room_id = room.id().ok().flatten().map(|id| id.to_string());
    Ok(leaders::running_for_located(
        &leaders::directory()?,
        room.path(),
        room_id.as_deref(),
        &RoomPaths::read(),
    ))
}

fn describe(found: &leaders::Found) -> String {
    let record = &found.record;
    format!(
        "PID {} ({}, {})",
        record.pid, record.account, record.program
    )
}

/// Ends `record`'s leader as the app does and revokes its wake registration. Returns the processes
/// it left that still need attention, one `PID name` each.
fn end(room: &Room, record: &leaders::Record) -> Result<Vec<String>> {
    let hangup = SettingsFile::load_default()
        .map(|file| file.settings().leader.end_grace_ms)
        .unwrap_or_else(|_| {
            roomia_core::settings::Settings::default()
                .leader
                .end_grace_ms
        });
    let grace = leaders::Grace {
        hangup: Duration::from_millis(hangup),
        ..leaders::Grace::default()
    };
    let ended = leaders::end_and_check(record, grace).context("could not end the leader")?;
    wake::revoke_record_on_disk(room.path(), record);
    Ok(match ended {
        leaders::Resume::Ready => Vec::new(),
        leaders::Resume::AskAbout(left) => left
            .remaining
            .iter()
            .map(|process| format!("{} {}", process.pid, crate::plain_line(&process.name)))
            .collect(),
    })
}

/// `roomia leader stop [--pid PID]`.
pub fn leader_stop(room: &Room, pid: Option<u32>) -> Result<()> {
    let mut found = running(room)?;
    if let Some(pid) = pid {
        found.retain(|found| found.record.pid == pid);
        ensure!(
            !found.is_empty(),
            "no leader of this room runs as PID {pid}"
        );
    }
    match found.as_slice() {
        [] => println!("No leader of this room is running."),
        [one] => {
            let left = end(room, &one.record)?;
            println!("Ended the leader {}.", describe(one));
            if !left.is_empty() {
                println!("Processes it started still run: {}", left.join(", "));
            }
        }
        several => bail!(
            "several leaders of this room run: {}; name one with --pid",
            several.iter().map(describe).collect::<Vec<_>>().join("; ")
        ),
    }
    Ok(())
}

/// `roomia lead ACCOUNT --take-over`: end the room's running leader and say which session to
/// resume, as the app's "Resume here and end the other". Everything that can be checked is checked
/// before the other leader is ended. Leaves the process in the other leader's folder, where its
/// program looks for the session. `room` must have an absolute path.
pub fn take_over(room: &Room, account: &str, extra: &[String]) -> Result<lead::Resume> {
    let lead = lead::resolve(account)?;
    let found = running(room)?;
    let other = match found.as_slice() {
        [one] => &one.record,
        [] => bail!("no leader of this room is running; use `roomia lead {account} --resume`"),
        several => bail!(
            "several leaders of this room run: {}; end the others with `roomia leader stop --pid`",
            several.iter().map(describe).collect::<Vec<_>>().join("; ")
        ),
    };
    ensure!(
        other.account == lead.name,
        "the running leader is account {}, and its session can only be taken over by it: \
         `roomia lead {} --take-over`",
        other.account,
        other.account
    );
    let session = match leaders::resume_choice(other) {
        leaders::TakeOver::ById(id) => Some(id),
        leaders::TakeOver::Picker => None,
        leaders::TakeOver::No(why) => bail!("{why}; the leader was left running"),
    };
    let resume = lead::Resume {
        session,
        fork: false,
    };
    lead::session_args(&lead.service, Some(&resume), extra)?;
    let left = end(room, other)?;
    ensure!(
        left.is_empty(),
        "the leader was ended, but processes it started still run: {}. Nothing was resumed; end \
         them or go on anyway with `roomia lead {account} --resume{}`",
        left.join(", "),
        resume
            .session
            .as_deref()
            .map(|id| format!(" {id}"))
            .unwrap_or_default()
    );
    change_to(&other.workspace)?;
    Ok(resume)
}

fn change_to(folder: &Path) -> Result<()> {
    if folder.is_dir() {
        env::set_current_dir(folder)
            .with_context(|| format!("could not enter {}", folder.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixed(Result<String, String>);

    impl Fetch for Fixed {
        fn get(&self, _url: &str) -> Result<String, String> {
            self.0.clone()
        }
    }

    const BUILT: Build = Build {
        version: "0.13.0",
        tag: "v0.13.0",
        commit: "abc1234",
        date: "2026-12-10T12:00:00+01:00",
    };

    #[test]
    fn update_report_names_the_download_page_only_for_a_newer_release() {
        let release = |tag: &str| {
            Fixed(Ok(format!(
                r#"[{{"tag_name":"{tag}","published_at":"2026-12-11T00:00:00Z"}}]"#
            )))
        };
        let current = update_report(&release("v0.13.0"), &BUILT).unwrap();
        assert!(current.ends_with("Already up to date"), "{current}");
        let newer = update_report(&release("v0.14.0"), &BUILT).unwrap();
        assert!(newer.contains("New build available: v0.14.0"), "{newer}");
        assert_eq!(newer.lines().count(), 3, "{newer}");
        let error = update_report(&Fixed(Err("timed out".into())), &BUILT).unwrap_err();
        assert_eq!(error.to_string(), "Could not check: timed out");
    }
}
