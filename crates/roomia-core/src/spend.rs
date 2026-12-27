//! Spend without job: a rise in an account's quota readings while no Roomia job and no recorded
//! leader of that account was running, in any registered room. A status reading following
//! leader API activity also explains the rise ending at that reading after the leader exits.
//!
//! Roomia only sees what it reads. The series is the account's reading history (`burn`), so a
//! rise is found when two readings of the same window and period straddle the spend: Codex reads
//! its newest rollout, so a direct `codex exec` shows at the next read; a Claude account outside
//! the leader only gets new readings from jobs and its status line. The rise is percent points of
//! the provider's window, never tokens. Entries are kept in
//! `$XDG_CACHE_HOME/roomia/spend-without-job.jsonl` (one JSON line each, never twice).

use roomia_platform::fs::FileLock as _;
use std::{
    cmp::Reverse,
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
};

use chrono::{DateTime, Local, TimeDelta, Utc};
use serde::{Deserialize, Serialize};

use crate::burn::{self, Sample};

/// A smaller rise can be rounding: readings are whole percents and Codex windows drift.
pub const MIN_POINTS: f32 = 2.0;
/// Readings carry the provider's event time, which can trail a job's start or end a little.
const SLACK: TimeDelta = TimeDelta::minutes(2);
/// The briefing shows entries whose rise ended this recently.
pub const SHOW_HOURS: i64 = 24;
/// Entries shown in detail in the briefing and queued for the inbox.
pub const SHOW_MAX: usize = 3;
const KEEP: usize = 500;

/// When something that may spend an account ran: a job (by agent, account and the accounts its
/// quota readings named) or a recorded leader.
#[derive(Clone, Debug)]
pub struct JobSpan {
    pub names: Vec<String>,
    pub started: DateTime<Utc>,
    /// `None` while it runs.
    pub finished: Option<DateTime<Utc>>,
}

impl JobSpan {
    fn covers(&self, from: DateTime<Utc>, to: DateTime<Utc>) -> bool {
        self.started - SLACK <= to && self.finished.is_none_or(|end| from <= end + SLACK)
    }
}

/// One rise no job explains.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Unexplained {
    /// The account id (`claude2`, `codex`).
    pub account: String,
    pub window: String,
    /// The provider times of the two readings.
    pub from: DateTime<Utc>,
    pub to: DateTime<Utc>,
    pub before: f32,
    pub after: f32,
}

impl Unexplained {
    fn points(&self) -> f32 {
        self.after - self.before
    }
}

/// Rises of `samples` (one account's history) of at least [`MIN_POINTS`] between two
/// consecutive readings of one window in one period, with no span of `spans` that names
/// `account` or one of `agents` overlapping them.
pub fn find(
    account: &str,
    agents: &[String],
    samples: &[Sample],
    spans: &[JobSpan],
) -> Vec<Unexplained> {
    let ours: Vec<_> = spans
        .iter()
        .filter(|span| {
            span.names
                .iter()
                .any(|name| name == account || agents.contains(name))
        })
        .collect();
    let mut samples: Vec<_> = samples.iter().collect();
    samples.sort_by(|a, b| a.window.cmp(&b.window).then(a.at.cmp(&b.at)));
    samples
        .windows(2)
        .filter_map(|pair| {
            let (a, b) = (pair[0], pair[1]);
            (a.window == b.window
                && burn::same_period(a.resets_at, b.resets_at)
                && b.used - a.used >= MIN_POINTS
                && !b.leader.as_ref().is_some_and(|leader| leader.activity)
                && !ours.iter().any(|span| span.covers(a.at, b.at)))
            .then(|| Unexplained {
                account: account.to_owned(),
                window: a.window.clone(),
                from: a.at,
                to: b.at,
                before: a.used,
                after: b.used,
            })
        })
        .collect()
}

/// The spans of every job in `room` and in each registered room with a job event since `since`,
/// and of every leader `roomia lead` recorded as running. A leader that exited is no longer
/// recorded, so its past spend is not covered.
pub fn spans(room: &Path, since: DateTime<Utc>) -> Vec<JobSpan> {
    let room = roomia_platform::fs::canonicalize(room).unwrap_or_else(|_| room.to_owned());
    let mut rooms = crate::registry::rooms_active_since(since);
    if !rooms.contains(&room) {
        rooms.push(room);
    }
    let jobs = rooms
        .iter()
        .flat_map(|room| crate::jobs::Jobs::spans_at(room).unwrap_or_default());
    let leaders = crate::leaders::directory()
        .map(|dir| crate::leaders::running_in(&dir))
        .unwrap_or_default()
        .into_values()
        .flatten()
        .map(|found| JobSpan {
            names: vec![found.record.account],
            started: found.record.started,
            finished: None,
        });
    jobs.chain(leaders).collect()
}

/// Find, keep and return the spend without job of one account from its reading history
/// `samples`, looking at readings of the last [`SHOW_HOURS`] only (older job events may be gone
/// from the room registry).
pub fn detect(
    home: &Path,
    account: &str,
    agents: &[String],
    samples: &[Sample],
    spans: &[JobSpan],
    now: DateTime<Utc>,
) -> Vec<Unexplained> {
    let since = now - TimeDelta::hours(SHOW_HOURS);
    let recent: Vec<_> = samples
        .iter()
        .filter(|sample| sample.at >= since)
        .cloned()
        .collect();
    let found = find(account, agents, &recent, spans);
    let _ = record(&path(home), &found);
    found
}

pub fn path(home: &Path) -> PathBuf {
    crate::quota::cache_dir(home).join("spend-without-job.jsonl")
}

pub fn load(path: &Path) -> Vec<Unexplained> {
    fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Append the entries of `found` not kept yet, under a lock on the folder (briefings of several
/// rooms may record at once). Trims to the newest [`KEEP`].
pub fn record(path: &Path, found: &[Unexplained]) -> anyhow::Result<()> {
    if found.is_empty() {
        return Ok(());
    }
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(parent)?;
    let lock = roomia_platform::fs::open_dir_lock(parent)?;
    lock.lock_file()?;
    let _guard = crate::state::UnlockOnDrop(lock);
    let old = load(path);
    let new: Vec<_> =
        found
            .iter()
            .filter(|entry| !old.contains(entry))
            .fold(Vec::new(), |mut new, entry| {
                if !new.contains(&entry) {
                    new.push(entry);
                }
                new
            });
    if new.is_empty() {
        return Ok(());
    }
    let line = |entry: &Unexplained| serde_json::to_string(entry).ok().map(|line| line + "\n");
    if old.len() + new.len() > KEEP {
        let skip = old.len() + new.len() - KEEP;
        let text: String = old
            .iter()
            .chain(new.iter().copied())
            .skip(skip)
            .filter_map(line)
            .collect();
        return crate::room::atomic_write(path, text.as_bytes());
    }
    let text: String = new.into_iter().filter_map(line).collect();
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(text.as_bytes())?;
    Ok(())
}

/// The kept entries of `accounts` whose rise ended in the last [`SHOW_HOURS`], newest first.
pub fn recent<'a>(
    entries: &'a [Unexplained],
    accounts: &[String],
    now: DateTime<Utc>,
) -> Vec<&'a Unexplained> {
    let mut recent: Vec<_> = entries
        .iter()
        .filter(|entry| accounts.contains(&entry.account))
        .filter(|entry| entry.to <= now && now - entry.to <= TimeDelta::hours(SHOW_HOURS))
        .collect();
    recent.sort_by_key(|entry| Reverse(entry.to));
    recent
}

/// One briefing line with totals per account and details for the newest rises.
/// Takes the newest-first entries from [`recent`]. `show` turns an id into its name.
pub fn briefing_line(recent: &[&Unexplained], show: impl Fn(&str) -> String) -> Option<String> {
    if recent.is_empty() {
        return None;
    }
    let mut counts = BTreeMap::new();
    for entry in recent {
        *counts.entry(entry.account.as_str()).or_insert(0) += 1;
    }
    let accounts: Vec<_> = counts
        .into_iter()
        .map(|(account, count)| format!("{} ×{count}", show(account)))
        .collect();
    let time = |at: DateTime<Utc>| at.with_timezone(&Local).format("%H:%M").to_string();
    let details: Vec<_> = recent
        .iter()
        .take(SHOW_MAX)
        .map(|entry| {
            format!(
                "{} {} +{:.0}% {}-{}",
                show(&entry.account),
                entry.window,
                entry.points(),
                time(entry.from),
                time(entry.to)
            )
        })
        .collect();
    Some(format!(
        "Warning: spend without job: {} (latest: {}). No Roomia job ran then; a direct agent CLI? Use `call_agent`.",
        accounts.join(", "),
        details.join(", ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(minute: i64) -> DateTime<Utc> {
        "2026-12-09T10:00:00Z".parse::<DateTime<Utc>>().unwrap() + TimeDelta::minutes(minute)
    }

    fn sample(minute: i64, used: f32) -> Sample {
        Sample {
            at: at(minute),
            window: "5 h".into(),
            used,
            resets_at: Some(at(300)),
            captured: None,
            leader: None,
        }
    }

    fn span(name: &str, from: i64, to: Option<i64>) -> JobSpan {
        JobSpan {
            names: vec![name.into()],
            started: at(from),
            finished: to.map(at),
        }
    }

    #[test]
    fn a_rise_with_no_job_is_spend_without_job() {
        let samples = [sample(0, 10.0), sample(30, 16.0), sample(60, 17.0)];
        let found = find("codex2", &[], &samples, &[]);
        // 10 -> 16 is a rise; 16 -> 17 is under MIN_POINTS.
        assert_eq!(found.len(), 1);
        assert_eq!((found[0].before, found[0].after), (10.0, 16.0));
        assert_eq!((found[0].from, found[0].to), (at(0), at(30)));
    }

    #[test]
    fn only_the_rise_ending_in_leader_activity_is_explained() {
        let mut samples = [sample(0, 10.0), sample(30, 16.0), sample(60, 20.0)];
        samples[1].leader = Some(crate::burn::LeaderReading {
            session: "leader".into(),
            activity: true,
        });
        let found = find("claude2", &[], &samples, &[]);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].from, at(30));
        samples[1].leader.as_mut().unwrap().activity = false;
        assert_eq!(find("claude2", &[], &samples, &[]).len(), 2);
    }

    #[test]
    fn a_job_of_the_account_or_one_of_its_agents_explains_the_rise() {
        let samples = [sample(0, 10.0), sample(30, 16.0)];
        assert!(find("codex2", &[], &samples, &[span("codex2", 5, Some(20))]).is_empty());
        let agents = ["codex-review".to_owned()];
        assert!(
            find(
                "codex2",
                &agents,
                &samples,
                &[span("codex-review", 5, Some(20))]
            )
            .is_empty()
        );
        // A running job explains everything after its start.
        assert!(find("codex2", &[], &samples, &[span("codex2", -60, None)]).is_empty());
        // Another account's job, or a job that ended before the first reading, does not.
        assert_eq!(
            find("codex2", &[], &samples, &[span("claude2", 5, Some(20))]).len(),
            1
        );
        assert_eq!(
            find("codex2", &[], &samples, &[span("codex2", -60, Some(-10))]).len(),
            1
        );
    }

    #[test]
    fn readings_of_another_period_or_window_are_not_compared() {
        let mut after_reset = sample(30, 40.0);
        after_reset.resets_at = Some(at(600));
        assert!(find("codex", &[], &[sample(0, 10.0), after_reset], &[]).is_empty());
        let mut weekly = sample(30, 40.0);
        weekly.window = "Weekly".into();
        assert!(find("codex", &[], &[sample(0, 10.0), weekly], &[]).is_empty());
    }

    #[test]
    fn records_each_entry_once_and_shows_recent_ones_on_one_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("spend.jsonl");
        let found = find("codex2", &[], &[sample(0, 10.0), sample(30, 16.0)], &[]);
        record(&path, &found).unwrap();
        record(&path, &found).unwrap();
        let kept = load(&path);
        assert_eq!(kept, found);
        let accounts = ["codex2".into()];
        let line = briefing_line(&recent(&kept, &accounts, at(60)), |id| format!("{id}!")).unwrap();
        assert!(
            line.starts_with("Warning: spend without job: codex2! ×1 (latest: codex2! 5 h +6% "),
            "{line}"
        );
        assert!(recent(&kept, &["claude".into()], at(60)).is_empty());
        let later = at(60) + TimeDelta::hours(SHOW_HOURS + 1);
        assert!(recent(&kept, &accounts, later).is_empty());
        assert_eq!(briefing_line(&[], str::to_owned), None);
    }

    #[test]
    fn counts_accounts_even_when_their_details_are_too_old_to_show() {
        let entry = |account: &str, minute, after| Unexplained {
            account: account.into(),
            window: "5 h".into(),
            from: at(minute - 1),
            to: at(minute),
            before: 10.0,
            after,
        };
        let kept = [
            entry("codex", 4, 16.0),
            entry("claude", 1, 12.0),
            entry("codex", 2, 14.0),
            entry("codex", 3, 15.0),
            entry("other", 5, 20.0),
            entry("claude", -1500, 19.0),
            entry("claude", 61, 19.0),
        ];
        let accounts = ["claude".into(), "codex".into()];
        let line = briefing_line(&recent(&kept, &accounts, at(60)), str::to_owned).unwrap();
        assert!(line.contains("claude ×1, codex ×3 (latest: "), "{line}");
        assert_eq!(line.matches("5 h").count(), 3, "{line}");
        assert!(line.find("+6%") < line.find("+5%"), "{line}");
        assert!(line.find("+5%") < line.find("+4%"), "{line}");
        assert!(!line.contains("+2%"), "{line}");
    }
}
