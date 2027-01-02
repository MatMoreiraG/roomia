//! Token totals over several rooms: per room and per agent and account, with the leader and the
//! jobs apart, read from the job history, the cost log and the ended leader sessions. The app's
//! Usage screen and room lines and `roomia cost --all-rooms` share it. What is not recorded or
//! cannot be read is unknown, never zero. Every read blocks.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use chrono::{DateTime, TimeDelta, Utc};

use crate::{
    accounts,
    jobs::Status,
    leader_usage::{self, LogDirs},
    leaders,
    names::Names,
    quota,
    registry::RoomPaths,
    room::Room,
    view,
};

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

    /// The figure as text, in the caller's words.
    pub fn render(
        &self,
        unknown: &str,
        none: &str,
        and_unknown: impl FnOnce(&str) -> String,
    ) -> String {
        match (self.recorded, self.unknown) {
            (true, false) => abbreviate_tokens(self.tokens),
            (true, true) => and_unknown(&abbreviate_tokens(self.tokens)),
            (false, true) => unknown.to_owned(),
            (false, false) => none.to_owned(),
        }
    }
}

/// `950`, `950K`, `1.2M`, `48M`, `1.3B`: K/M/B steps, one decimal under 10.
pub fn abbreviate_tokens(tokens: u64) -> String {
    if tokens < 1_000 {
        return tokens.to_string();
    }
    let units = [(1e3, 'K'), (1e6, 'M'), (1e9, 'B')];
    for (ix, (size, suffix)) in units.iter().enumerate() {
        let value = tokens as f64 / size;
        let text = if value < 9.95 {
            format!("{value:.1}")
        } else {
            format!("{value:.0}")
        };
        // Three digits at most: 999_999 (1000K) and 1_200_000 (1200K) step up to the next unit.
        if ix + 1 == units.len() || value < 999.5 {
            return format!("{text}{suffix}");
        }
    }
    unreachable!("the last unit always returns")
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
pub struct Owners {
    pub names: Names,
    /// A registered account, by id and by shown name, to its service.
    pub services: HashMap<String, String>,
    /// Leader session id to the shown name of its account.
    pub sessions: HashMap<String, String>,
}

impl Owners {
    pub fn load() -> Self {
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
            .map_or_else(|| program_behind(agent), String::as_str);
        (program.to_owned(), self.names.show(account).to_owned())
    }
}

/// The program behind an instance name: `claude2` is `claude`, `codex-review` is `codex`. Names
/// that do not start with a known program are returned as they are.
fn program_behind(agent: &str) -> &str {
    const PROGRAMS: [&str; 9] = [
        "claude", "codex", "opencode", "copilot", "local", "agy", "gemini", "cursor", "devin",
    ];
    PROGRAMS
        .into_iter()
        .find(|program| agent.starts_with(program))
        .unwrap_or(agent)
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

/// The report of `rooms` once the sessions that ended in their workspaces are counted, so that
/// those no `roomia lead` run has recorded are in it too. Writes the rooms' sessions files.
pub fn read(rooms: &[(String, PathBuf)], now: DateTime<Utc>, owners: &Owners) -> Report {
    let store = leader_usage::sessions_dir().ok();
    let uncounted = match (&store, leader_usage::running_leaders()) {
        (Some(store), Ok(running)) => catch_up(rooms, store, &LogDirs::registered(), &running),
        _ => rooms.iter().map(|(_, path)| path.clone()).collect(),
    };
    assemble(rooms, now, store.as_deref(), owners, &uncounted)
}

/// Records the ended leader sessions of `rooms` in `store`. Returns the folders of the rooms
/// whose sessions could not be kept; a room that cannot be opened is left to the report.
fn catch_up(
    rooms: &[(String, PathBuf)],
    store: &Path,
    dirs: &LogDirs,
    running: &[leaders::Record],
) -> HashSet<PathBuf> {
    let paths = RoomPaths::read();
    let (folders, opened): (Vec<&PathBuf>, Vec<Room>) = rooms
        .iter()
        .filter_map(|(_, path)| Some((path, open_room(path, &paths)?)))
        .unzip();
    leader_usage::catch_up_all(store, &opened, dirs, running)
        .into_iter()
        .map(|ix| folders[ix].clone())
        .collect()
}

/// The report of `rooms` (name and folder) at `now`, with the leader sessions kept in
/// `sessions`.
pub fn build(
    rooms: &[(String, PathBuf)],
    now: DateTime<Utc>,
    sessions: Option<&Path>,
    owners: &Owners,
) -> Report {
    assemble(rooms, now, sessions, owners, &HashSet::new())
}

/// [`build`], with the leader of each room in `uncounted` not known in full.
fn assemble(
    rooms: &[(String, PathBuf)],
    now: DateTime<Utc>,
    sessions: Option<&Path>,
    owners: &Owners,
    uncounted: &HashSet<PathBuf>,
) -> Report {
    let paths = RoomPaths::read();
    let day = now - TimeDelta::hours(24);
    let mut report = Report::default();
    let mut accounts = HashMap::<(String, Option<String>), Split>::new();
    // Rooms of one workspace list the same leader sessions: the totals count each once.
    let mut seen = HashSet::new();
    for (name, path) in rooms {
        let mut found = records_of(path, now, day, &paths, sessions, owners);
        found.leader_lost |= uncounted.contains(path);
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
pub struct Record {
    pub agent: String,
    pub account: Option<String>,
    /// The session id of a leader's record; `None` for a job's.
    pub session: Option<String>,
    pub spans: Spans,
}

/// One room's records, and which of its sources could not be read.
#[derive(Default)]
pub struct RoomRecords {
    pub records: Vec<Record>,
    pub jobs_lost: bool,
    pub leader_lost: bool,
}

/// Follows a moved room by its saved path.
fn open_room(path: &Path, paths: &RoomPaths) -> Option<Room> {
    let location = if path.join("sessions.json").is_file() {
        paths.current(path)
    } else {
        paths.saved(path).ok()?
    };
    match location {
        Some(location) => Room::open_located(&location).ok(),
        None if path.exists() => Room::open(path).ok(),
        None => None,
    }
}

/// The records of the room at `room_path`. The day span starts at `day`, the week span seven
/// days before `now`. A job is in a span when its start or finish is, a leader session when its
/// last log entry is.
pub fn records_of(
    room_path: &Path,
    now: DateTime<Utc>,
    day: DateTime<Utc>,
    paths: &RoomPaths,
    sessions: Option<&Path>,
    owners: &Owners,
) -> RoomRecords {
    let mut found = RoomRecords::default();
    let Some(room) = open_room(room_path, paths) else {
        found.jobs_lost = true;
        found.leader_lost = true;
        return found;
    };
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

/// A job counts for a window when its start or its finish is at or after the window's start.
fn in_window(job: &view::JobView, start: DateTime<Utc>) -> bool {
    job.started >= start || job.finished.is_some_and(|finished| finished >= start)
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::{adapter::Usage, leader_usage::EndedSession};

    fn now() -> DateTime<Utc> {
        "2026-12-30T12:00:00Z".parse().unwrap()
    }

    fn room(root: &Path, name: &str) -> PathBuf {
        let room = root.join(name).join(".roomia");
        fs::create_dir_all(room.join("jobs")).unwrap();
        fs::write(room.join("sessions.json"), "{}").unwrap();
        room
    }

    fn job(room: &Path, id: &str, hours_ago: i64) {
        let at = (now() - TimeDelta::hours(hours_ago)).to_rfc3339();
        fs::write(
            room.join("jobs").join(format!("{id}.json")),
            format!(
                r#"{{"id":"{id}","status":"done","agent":"claude","account":"work",
                   "task":"task","started":"{at}","finished":"{at}","pid":0}}"#,
            ),
        )
        .unwrap();
    }

    fn cost(room: &Path, id: &str, tokens: u64) {
        use std::io::Write;
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(room.join("costs.log"))
            .unwrap();
        writeln!(
            file,
            r#"{{"time":"{}","agent":"claude","account":"work","model":null,"effort":null,"input_tokens":{tokens},"cached_tokens":0,"output_tokens":0,"seconds":1.0,"session":"s","job":"{id}"}}"#,
            now().to_rfc3339(),
        )
        .unwrap();
    }

    fn leader(store: &Path, room: &Path, id: &str, tokens: u64) {
        use std::io::Write;
        let session = EndedSession {
            session_id: id.into(),
            adapter: "claude".into(),
            usage: Usage {
                input_tokens: tokens,
                cached_tokens: 0,
                output_tokens: 0,
            },
            ended_at: now(),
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

    #[test]
    fn totals_jobs_and_leader_sessions_over_rooms_by_room_and_account() {
        let dir = crate::canonical_tempdir().unwrap();
        let a = room(dir.path(), "a");
        let b = room(dir.path(), "b");
        job(&a, "new", 1);
        cost(&a, "new", 100);
        job(&b, "old", 48);
        cost(&b, "old", 200);
        let store = dir.path().join("sessions");
        leader(&store, &a, "l1", 7);
        let owners = Owners {
            sessions: HashMap::from([("l1".into(), "work".into())]),
            ..Owners::default()
        };

        let rooms = [("a".into(), a), ("b".into(), b)];
        let report = build(&rooms, now(), Some(&store), &owners);

        assert_eq!(report.rooms[0].usage.total().day.tokens, 107);
        assert_eq!(report.rooms[1].usage.total().day, Tally::default());
        assert_eq!(report.rooms[1].usage.total().all.tokens, 200);
        assert_eq!(report.total.total().all.tokens, 307);
        assert_eq!(report.accounts.len(), 1);
        assert_eq!(report.accounts[0].account.as_deref(), Some("work"));
        assert_eq!(report.accounts[0].usage.total().all.tokens, 307);
        assert_eq!(report.unread_rooms, 0);
    }

    #[test]
    fn counts_past_sessions_no_leader_run_recorded_and_says_what_is_known() {
        let dir = crate::canonical_tempdir().unwrap();
        let a = room(dir.path(), "a");
        let b = room(dir.path(), "b");
        let project = dir.path().join("claude/projects/p");
        fs::create_dir_all(&project).unwrap();
        for (path, id, tokens) in [(&a, "l1", 7), (&b, "l2", 20)] {
            let line = serde_json::json!({
                "type": "assistant",
                "cwd": Room::open(path).unwrap().workspace(),
                "timestamp": now().to_rfc3339(),
                "message": {"id": id, "usage": {"input_tokens": tokens, "output_tokens": 0}}
            });
            fs::write(project.join(format!("{id}.jsonl")), format!("{line}\n")).unwrap();
        }
        let logs = LogDirs {
            claude: [dir.path().join("claude")].into(),
            ..LogDirs::default()
        };
        let store = dir.path().join("sessions");
        let rooms = [
            ("a".into(), a),
            ("b".into(), b),
            ("gone".into(), dir.path().join("gone")),
        ];

        let uncounted = catch_up(&rooms, &store, &logs, &[]);
        let report = assemble(&rooms, now(), Some(&store), &Owners::default(), &uncounted);

        assert!(uncounted.is_empty());
        assert_eq!(report.rooms[0].usage.leader.all.tokens, 7);
        assert_eq!(report.rooms[1].usage.leader.all.tokens, 20);
        // The room that is gone leaves the total short, not without a figure.
        assert_eq!(report.total.leader.all.tokens, 27);
        assert!(report.total.leader.all.recorded);
        assert!(report.total.leader.all.unknown);
        assert_eq!(report.unread_rooms, 1);

        // A store that cannot be written leaves the leader unknown.
        let blocked = dir.path().join("blocked");
        fs::write(&blocked, "").unwrap();
        let uncounted = catch_up(&rooms[..1], &blocked, &logs, &[]);
        let report = assemble(
            &rooms[..1],
            now(),
            Some(&blocked),
            &Owners::default(),
            &uncounted,
        );
        assert!(report.total.leader.all.unknown);
        assert!(!report.total.leader.all.recorded);
    }

    #[test]
    fn a_room_that_cannot_be_read_is_unknown_never_zero() {
        let dir = crate::canonical_tempdir().unwrap();
        let rooms = [("gone".into(), dir.path().join("gone"))];

        let report = build(&rooms, now(), None, &Owners::default());

        assert!(report.total.total().all.unknown);
        assert!(!report.total.total().all.recorded);
        assert_eq!(report.unread_rooms, 1);
    }
}
