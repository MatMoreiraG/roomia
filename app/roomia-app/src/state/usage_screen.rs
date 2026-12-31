//! The Usage screen's figures: every room's recorded tokens over the last 24 hours, 7 days and
//! all time, in total, per room and per agent and account, with the leader and the jobs apart.
//! `roomia_core::usage` totals them, as for the sidebar's room lines (`room_usage`) and
//! `roomia cost --all-rooms`. What is not recorded or cannot be read is unknown, never zero.
//! Pure state — no GPUI. [`read`] blocks, so views run it on a background thread.

use std::{fmt::Display, path::PathBuf};

use chrono::{DateTime, TimeZone, Utc};
use roomia_core::leader_usage;
pub use roomia_core::usage::{
    AccountFigures, Owners, Report, RoomFigures, Spans, Split, Tally, build,
};

use super::{room::QuotaStatus, rooms::RoomList};

mod words {
    use roomia_i18n::t;

    pub fn unknown() -> &'static str {
        t("usage.unknown", "Unknown")
    }
    pub fn none() -> &'static str {
        t("usage.none", "None recorded")
    }
    pub fn and_unknown(tokens: &str) -> String {
        t("usage.and_unknown", "{tokens} + unknown").replace("{tokens}", tokens)
    }
    pub fn resets(time: &str) -> String {
        t("usage.resets", "resets {time}").replace("{time}", time)
    }
    pub fn reset_unknown() -> &'static str {
        t("usage.reset_unknown", "reset time unknown")
    }
}

/// A figure in the screen's words.
pub trait TallyText {
    fn text(&self) -> String;
}

impl TallyText for Tally {
    fn text(&self) -> String {
        self.render(words::unknown(), words::none(), words::and_unknown)
    }
}

/// Every room in the registry, those hidden from the sidebar included.
pub fn read(include_temporary: bool) -> Result<Report, String> {
    let (entries, _) = super::read::rooms(include_temporary);
    let rooms: Vec<(String, PathBuf)> = RoomList::build(&entries?, true)
        .rows
        .into_iter()
        .map(|row| {
            let name = match row.hint {
                Some(hint) => format!("{} · {hint}", row.name),
                None => row.name,
            };
            (name, row.path)
        })
        .collect();
    let sessions = leader_usage::sessions_dir().ok();
    Ok(build(
        &rooms,
        Utc::now(),
        sessions.as_deref(),
        &Owners::load(),
    ))
}

/// Whether a quota block's account can be used, as far as its reading says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Standing {
    Available,
    NotAvailable,
    Unknown,
}

pub fn standing(status: &QuotaStatus) -> Standing {
    match status {
        QuotaStatus::Availability(status) if status.available => Standing::Available,
        QuotaStatus::Availability(_) => Standing::NotAvailable,
        QuotaStatus::Error(_) => Standing::Unknown,
        QuotaStatus::Windows(windows) => {
            let spent = windows.iter().any(|window| {
                window.used_percent.is_some_and(|used| {
                    used >= 100.0 || window.cap.is_some_and(|cap| used >= f32::from(cap))
                })
            });
            if spent {
                Standing::NotAvailable
            } else if windows.iter().any(|window| window.used_percent.is_some()) {
                Standing::Available
            } else {
                Standing::Unknown
            }
        }
    }
}

/// `resets 2026-12-31 15:00` in `zone`, or that the time is unknown.
pub fn reset_text<Z>(reset: Option<DateTime<Utc>>, zone: &Z) -> String
where
    Z: TimeZone,
    Z::Offset: Display,
{
    match reset {
        Some(reset) => words::resets(
            &reset
                .with_timezone(zone)
                .format("%Y-%m-%d %H:%M")
                .to_string(),
        ),
        None => words::reset_unknown().to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, fs, io::Write, path::Path};

    use chrono::TimeDelta;
    use roomia_core::{adapter::Usage, leader_usage::EndedSession, room::Room};

    use super::*;
    use crate::state::room::{QuotaLevel, QuotaWindow};

    fn now() -> DateTime<Utc> {
        "2026-12-30T12:00:00Z".parse().unwrap()
    }

    fn ago(hours: i64) -> DateTime<Utc> {
        now() - TimeDelta::hours(hours)
    }

    fn room(name: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = crate::state::test_temp_dir();
        let room = dir.path().join(name);
        fs::create_dir_all(room.join("jobs")).unwrap();
        fs::write(room.join("sessions.json"), "{}").unwrap();
        (dir, room)
    }

    fn job(room: &Path, id: &str, account: &str, started: DateTime<Utc>) {
        let started = started.to_rfc3339();
        fs::write(
            room.join("jobs").join(format!("{id}.json")),
            format!(
                r#"{{"id":"{id}","status":"done","agent":"claude","account":"{account}",
                   "model":null,"effort":null,"task":"task {id}","started":"{started}",
                   "finished":"{started}","pid":0,"session":null,"error":null}}"#,
            ),
        )
        .unwrap();
    }

    fn cost(room: &Path, id: &str, account: &str, input: u64, output: u64) {
        let line = format!(
            r#"{{"time":"{}","agent":"claude","account":"{account}","model":null,"effort":null,"input_tokens":{input},"cached_tokens":0,"output_tokens":{output},"seconds":1.0,"session":"s","job":"{id}"}}"#,
            now().to_rfc3339(),
        );
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(room.join("costs.log"))
            .unwrap();
        writeln!(file, "{line}").unwrap();
    }

    fn leader(store: &Path, room: &Path, id: &str, adapter: &str, tokens: u64, ended: i64) {
        let session = EndedSession {
            session_id: id.into(),
            adapter: adapter.into(),
            usage: Usage {
                input_tokens: tokens,
                cached_tokens: 0,
                output_tokens: 0,
            },
            ended_at: ago(ended),
            log_bytes: 1,
        };
        fs::create_dir_all(store).unwrap();
        let room = Room::open(room).unwrap();
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(leader_usage::sessions_file(store, &room))
            .unwrap();
        writeln!(file, "{}", serde_json::to_string(&session).unwrap()).unwrap();
    }

    fn texts(spans: Spans) -> [String; 3] {
        [spans.day.text(), spans.week.text(), spans.all.text()]
    }

    fn named<'a>(report: &'a Report, account: Option<&str>, agent: &str) -> &'a Split {
        let row = report
            .accounts
            .iter()
            .find(|row| row.account.as_deref() == account && row.agent == agent);
        &row.expect("account row").usage
    }

    #[test]
    fn counts_each_span_with_the_leader_and_the_jobs_apart() {
        let (dir, a) = room("a");
        job(&a, "new", "work", ago(1));
        cost(&a, "new", "work", 100, 50);
        job(&a, "week", "work", ago(72));
        cost(&a, "week", "work", 1_850, 0);
        job(&a, "old", "other", ago(720));
        cost(&a, "old", "other", 5_000, 0);
        let store = dir.path().join("sessions");
        leader(&store, &a, "l1", "claude", 11, 2);
        leader(&store, &a, "l2", "codex", 22, 48);
        let owners = Owners {
            sessions: HashMap::from([("l1".into(), "work".into())]),
            ..Owners::default()
        };

        let report = build(&[("a".into(), a)], now(), Some(&store), &owners);

        assert_eq!(texts(report.total.jobs), ["150", "2.0K", "7.0K"]);
        assert_eq!(texts(report.total.leader), ["11", "33", "33"]);
        assert_eq!(report.rooms[0].usage, report.total);
        assert_eq!(report.unread_rooms, 0);
        let order: Vec<_> = report
            .accounts
            .iter()
            .map(|row| (row.account.as_deref(), row.agent.as_str()))
            .collect();
        assert_eq!(
            order,
            [
                (Some("other"), "claude"),
                (Some("work"), "claude"),
                (None, "codex"),
            ]
        );
        let work = named(&report, Some("work"), "claude");
        assert_eq!(texts(work.jobs), ["150", "2.0K", "2.0K"]);
        assert_eq!(texts(work.leader), ["11", "11", "11"]);
        let other = named(&report, Some("other"), "claude");
        assert_eq!(
            texts(other.jobs),
            ["None recorded", "None recorded", "5.0K"]
        );
    }

    #[test]
    fn a_leader_session_of_no_known_account_counts_once_and_leaves_accounts_unknown() {
        let (dir, a) = room("a");
        let (_keep, b) = room("b");
        job(&a, "new", "work", ago(1));
        cost(&a, "new", "work", 100, 0);
        let store = dir.path().join("sessions");
        leader(&store, &a, "shared", "claude", 7, 1);
        leader(&store, &b, "shared", "claude", 7, 1);

        let rooms = [("b".into(), b), ("a".into(), a)];
        let report = build(&rooms, now(), Some(&store), &Owners::default());

        assert_eq!(report.rooms[0].name, "a");
        assert_eq!(report.rooms[0].usage.leader.all.text(), "7");
        assert_eq!(report.rooms[1].usage.leader.all.text(), "7");
        assert_eq!(report.total.leader.all.text(), "7");
        let work = named(&report, Some("work"), "claude");
        assert_eq!(work.leader.all.text(), "Unknown");
        assert_eq!(named(&report, None, "claude").leader.all.text(), "7");
    }

    #[test]
    fn what_is_not_recorded_or_cannot_be_read_is_unknown_never_zero() {
        let (dir, a) = room("a");
        job(&a, "priced", "work", ago(1));
        cost(&a, "priced", "work", 100, 0);
        // Ran, but nothing was logged; and a call that reported no tokens.
        job(&a, "unpriced", "work", ago(1));
        job(&a, "silent", "quiet", ago(1));
        cost(&a, "silent", "quiet", 0, 0);
        let (_keep, empty) = room("empty");
        let store = dir.path().join("sessions");
        let gone = dir.path().join("gone");

        let rooms = [
            ("a".into(), a),
            ("empty".into(), empty),
            ("gone".into(), gone),
        ];
        let report = build(&rooms, now(), Some(&store), &Owners::default());

        assert_eq!(report.rooms[0].usage.jobs.day.text(), "100 + unknown");
        assert_eq!(report.rooms[1].usage.jobs.all.text(), "None recorded");
        assert_eq!(report.rooms[2].usage.jobs.all.text(), "Unknown");
        assert_eq!(report.rooms[2].usage.leader.all.text(), "Unknown");
        assert_eq!(report.total.jobs.all.text(), "100 + unknown");
        assert_eq!(report.total.leader.all.text(), "Unknown");
        assert_eq!(report.unread_rooms, 1);
        let quiet = named(&report, Some("quiet"), "claude");
        assert_eq!(quiet.jobs.all.text(), "Unknown");

        // Without a place for the leader sessions, the leader is unknown everywhere.
        let report = build(&rooms[1..2], now(), None, &Owners::default());
        assert_eq!(report.total.leader.all.text(), "Unknown");
        assert_eq!(report.total.jobs.all.text(), "None recorded");
    }

    #[test]
    fn standing_and_reset_read_as_unknown_without_a_reading() {
        let window = |used_percent, cap| {
            QuotaStatus::Windows(vec![QuotaWindow {
                name: "Weekly".into(),
                used_percent,
                label: String::new(),
                reset: None,
                resets_at: None,
                stale: false,
                credits: None,
                age: None,
                ask: None,
                cap,
                level: QuotaLevel::Good,
            }])
        };
        assert_eq!(standing(&window(None, None)), Standing::Unknown);
        assert_eq!(standing(&window(Some(0.0), None)), Standing::Available);
        assert_eq!(standing(&window(Some(100.0), None)), Standing::NotAvailable);
        assert_eq!(
            standing(&window(Some(80.0), Some(80))),
            Standing::NotAvailable
        );
        assert_eq!(
            standing(&QuotaStatus::Error("no login".into())),
            Standing::Unknown
        );
        assert_eq!(reset_text(None, &Utc), "reset time unknown");
        assert_eq!(reset_text(Some(now()), &Utc), "resets 2026-12-30 12:00");
    }
}
