//! The Usage screen's figures: every room's recorded tokens over the last 24 hours, 7 days and
//! all time, in total, per room and per agent and account, with the leader and the jobs apart.
//! The records are those the sidebar's room lines read (`room_usage`): job history, the cost log
//! and the ended leader sessions. What is not recorded or cannot be read is unknown, never zero.
//! Pure state — no GPUI. [`read`] blocks, so views run it on a background thread.

use std::{
    collections::{HashMap, HashSet},
    fmt::Display,
    path::{Path, PathBuf},
};

use chrono::{DateTime, TimeDelta, TimeZone, Utc};
use roomia_core::{
    accounts, jobs::Status, leader_usage, names::Names, quota, registry::RoomPaths, view,
};

use super::{
    room::{QuotaStatus, program_of},
    room_usage::{abbreviate_tokens, in_window},
    rooms::RoomList,
};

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

/// One figure: what was recorded, and whether that is all of it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Tally {
    /// `input + output` tokens.
    pub tokens: u64,
    /// A record went into `tokens`.
    pub recorded: bool,
    /// Something ran whose tokens are not recorded, or a source could not be read.
    pub unknown: bool,
}

impl Tally {
    /// A recorded count. No call spends zero tokens, so zero means none were reported.
    fn of(tokens: u64) -> Self {
        Self {
            tokens,
            recorded: tokens > 0,
            unknown: tokens == 0,
        }
    }

    fn add(&mut self, other: Self) {
        self.tokens = self.tokens.saturating_add(other.tokens);
        self.recorded |= other.recorded;
        self.unknown |= other.unknown;
    }

    pub fn text(&self) -> String {
        match (self.recorded, self.unknown) {
            (true, false) => abbreviate_tokens(self.tokens),
            (true, true) => words::and_unknown(&abbreviate_tokens(self.tokens)),
            (false, true) => words::unknown().to_owned(),
            (false, false) => words::none().to_owned(),
        }
    }
}

/// One figure over the last 24 hours, the last 7 days and all time.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Spans {
    pub day: Tally,
    pub week: Tally,
    pub all: Tally,
}

impl Spans {
    fn of(figure: Tally, in_day: bool, in_week: bool) -> Self {
        let within = |yes: bool| if yes { figure } else { Tally::default() };
        Self {
            day: within(in_day),
            week: within(in_week),
            all: figure,
        }
    }

    fn add(&mut self, other: Self) {
        self.day.add(other.day);
        self.week.add(other.week);
        self.all.add(other.all);
    }

    /// Marks every span unknown: its source could not be read.
    fn lose(&mut self) {
        self.day.unknown = true;
        self.week.unknown = true;
        self.all.unknown = true;
    }

    /// Marks the spans in which `loose`, records of no known account, may belong here.
    fn doubt(&mut self, loose: &Self) {
        self.day.unknown |= loose.day.recorded;
        self.week.unknown |= loose.week.recorded;
        self.all.unknown |= loose.all.recorded;
    }
}

/// The leader's tokens and the jobs' tokens, apart.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Split {
    pub leader: Spans,
    pub jobs: Spans,
}

impl Split {
    /// The leader and the jobs together.
    pub fn total(&self) -> Spans {
        let mut total = self.leader;
        total.add(self.jobs);
        total
    }

    fn side(&mut self, leader: bool) -> &mut Spans {
        if leader {
            &mut self.leader
        } else {
            &mut self.jobs
        }
    }

    fn lose(&mut self, records: &RoomRecords) {
        if records.leader_lost {
            self.leader.lose();
        }
        if records.jobs_lost {
            self.jobs.lose();
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RoomFigures {
    pub name: String,
    pub path: PathBuf,
    pub usage: Split,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountFigures {
    /// The account's shown name; `None` when the record does not say which account ran.
    pub account: Option<String>,
    /// The program that ran: `claude`, `codex`...
    pub agent: String,
    pub usage: Split,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub total: Split,
    /// By name.
    pub rooms: Vec<RoomFigures>,
    /// By account name, then agent; records of an unknown account last.
    pub accounts: Vec<AccountFigures>,
    /// Rooms of which some record could not be read.
    pub unread_rooms: usize,
}

/// Who the records belong to, read once per report.
#[derive(Default)]
struct Owners {
    names: Names,
    /// A registered account, by id and by shown name, to its service.
    services: HashMap<String, String>,
    /// Leader session id to the shown name of its account.
    sessions: HashMap<String, String>,
}

impl Owners {
    fn load() -> Self {
        let names = Names::load();
        let registered = accounts::all();
        let mut services = HashMap::new();
        for account in &registered {
            services.insert(account.name.clone(), account.service.clone());
            services.insert(
                names.show(&account.name).to_owned(),
                account.service.clone(),
            );
        }
        let sessions = leader_accounts(&names, &registered);
        Self {
            names,
            services,
            sessions,
        }
    }

    /// The program and account of a job's record. A record without an account is its agent's.
    fn job(&self, agent: &str, account: Option<&str>) -> (String, String) {
        let account = account.unwrap_or(agent);
        let program = self
            .services
            .get(account)
            .map_or_else(|| program_of(agent), String::as_str);
        (program.to_owned(), self.names.show(account).to_owned())
    }
}

/// The account of each leader session the Claude status line recorded, found by the key of its
/// config folder. Sessions it did not record have no known account.
fn leader_accounts(names: &Names, registered: &[accounts::Account]) -> HashMap<String, String> {
    let Some(home) = roomia_platform::dirs::home() else {
        return HashMap::new();
    };
    let file = leader_usage::path(&home);
    if !file.is_absolute() {
        return HashMap::new();
    }
    // The main login runs with no config folder of its own, or in the CLI's.
    let mut keys = HashMap::from([(leader_usage::account_key(None), "claude".to_owned())]);
    for dir in [quota::primary_dir("claude"), quota::default_dir("claude")]
        .into_iter()
        .flatten()
    {
        keys.insert(leader_usage::account_key(Some(&dir)), "claude".to_owned());
    }
    for account in registered {
        if account.service == "claude" {
            for dir in account.session_dirs() {
                keys.insert(leader_usage::account_key(Some(&dir)), account.name.clone());
            }
        }
    }
    leader_usage::load(&file)
        .into_iter()
        .filter(|entry| entry.adapter == "claude")
        .filter_map(|entry| {
            let account = keys.get(&entry.account_key)?;
            Some((entry.session_id, names.show(account).to_owned()))
        })
        .collect()
}

/// Every room in the registry, those hidden from the sidebar included.
pub fn read(include_temporary: bool) -> Result<Report, String> {
    let (entries, _) = super::read::rooms(include_temporary);
    let rooms: Vec<_> = RoomList::build(&entries?, true)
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
    Ok(build(&rooms, Utc::now(), sessions.as_deref(), &Owners::load()))
}

/// The report of `rooms` (name and folder) at `now`, with the leader sessions kept in
/// `sessions`.
fn build(
    rooms: &[(String, PathBuf)],
    now: DateTime<Utc>,
    sessions: Option<&Path>,
    owners: &Owners,
) -> Report {
    let paths = RoomPaths::read();
    let mut report = Report::default();
    let mut accounts = HashMap::<(String, Option<String>), Split>::new();
    // Rooms of one workspace list the same leader sessions: the totals count each once.
    let mut seen = HashSet::new();
    for (name, path) in rooms {
        let found = records_of(path, now, &paths, sessions, owners);
        let mut usage = Split::default();
        usage.lose(&found);
        report.total.lose(&found);
        report.unread_rooms += usize::from(found.jobs_lost || found.leader_lost);
        for record in found.records {
            let leader = record.session.is_some();
            usage.side(leader).add(record.spans);
            if record.session.is_some_and(|id| !seen.insert(id)) {
                continue;
            }
            report.total.side(leader).add(record.spans);
            accounts
                .entry((record.agent, record.account))
                .or_default()
                .side(leader)
                .add(record.spans);
        }
        report.rooms.push(RoomFigures {
            name: name.clone(),
            path: path.clone(),
            usage,
        });
    }
    report
        .rooms
        .sort_by_cached_key(|room| (room.name.to_lowercase(), room.path.clone()));
    report.accounts = accounts
        .into_iter()
        .map(|((agent, account), usage)| AccountFigures {
            account,
            agent,
            usage,
        })
        .collect();
    report.accounts.sort_by_cached_key(|row| {
        (
            row.account.is_none(),
            row.account.as_deref().map(str::to_lowercase),
            row.account.clone(),
            row.agent.clone(),
        )
    });
    // A leader session of no known account may be any account's of its agent.
    let loose: Vec<_> = report
        .accounts
        .iter()
        .filter(|row| row.account.is_none())
        .map(|row| (row.agent.clone(), row.usage.leader))
        .collect();
    for row in report
        .accounts
        .iter_mut()
        .filter(|row| row.account.is_some())
    {
        for (agent, spans) in &loose {
            if *agent == row.agent {
                row.usage.leader.doubt(spans);
            }
        }
    }
    report
}

/// One job call, job without a token record, or ended leader session.
struct Record {
    agent: String,
    account: Option<String>,
    /// The session id of a leader's record; `None` for a job's.
    session: Option<String>,
    spans: Spans,
}

#[derive(Default)]
struct RoomRecords {
    records: Vec<Record>,
    jobs_lost: bool,
    leader_lost: bool,
}

fn records_of(
    room_path: &Path,
    now: DateTime<Utc>,
    paths: &RoomPaths,
    sessions: Option<&Path>,
    owners: &Owners,
) -> RoomRecords {
    let mut found = RoomRecords::default();
    let Ok(room) = super::read::open_room(room_path, paths) else {
        found.jobs_lost = true;
        found.leader_lost = true;
        return found;
    };
    let day = now - TimeDelta::hours(24);
    let week = now - TimeDelta::days(7);
    match sessions {
        None => found.leader_lost = true,
        Some(dir) => {
            let file = leader_usage::sessions_file(dir, &room);
            for session in leader_usage::ended_sessions(&file, &room) {
                let tokens = session
                    .usage
                    .input_tokens
                    .saturating_add(session.usage.output_tokens);
                found.records.push(Record {
                    agent: session.adapter,
                    account: owners.sessions.get(&session.session_id).cloned(),
                    session: Some(session.session_id),
                    spans: Spans::of(
                        Tally::of(tokens),
                        session.ended_at >= day,
                        session.ended_at >= week,
                    ),
                });
            }
        }
    }
    let Ok(jobs) = view::job_history(&room, now) else {
        found.jobs_lost = true;
        return found;
    };
    // A room that never logged a cost has no file, which is not a failed read.
    let costs = if room.path().join("costs.log").exists() {
        room.cost_history()
    } else {
        Ok(Vec::new())
    };
    let Ok(costs) = costs else {
        found.jobs_lost = true;
        return found;
    };
    let by_id: HashMap<&str, &view::JobView> =
        jobs.iter().map(|job| (job.id.as_str(), job)).collect();
    let job_record = |job: &view::JobView, owner: (String, String), figure: Tally| Record {
        agent: owner.0,
        account: Some(owner.1),
        session: None,
        spans: Spans::of(figure, in_window(job, day), in_window(job, week)),
    };
    let mut priced = HashSet::new();
    for entry in &costs {
        let Some(job) = entry.job.as_deref().and_then(|id| by_id.get(id)) else {
            continue;
        };
        priced.insert(job.id.as_str());
        let owner = owners.job(&entry.agent, entry.account.as_deref());
        let tokens = entry.input_tokens.saturating_add(entry.output_tokens);
        found
            .records
            .push(job_record(job, owner, Tally::of(tokens)));
    }
    for job in &jobs {
        // A queued job has not run yet, so it has nothing to record.
        if job.status == Status::Queued || priced.contains(job.id.as_str()) {
            continue;
        }
        // The view shows the account's name; the cost log and `job` go by id.
        let account = job.account.as_deref().map(|name| owners.names.id(name));
        let owner = owners.job(&job.agent, account);
        found.records.push(job_record(job, owner, Tally::of(0)));
    }
    found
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
    use std::{fs, io::Write};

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
