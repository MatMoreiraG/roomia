//! `roomia scores test`: the model test for one configuration, run by the person from the
//! terminal. Nothing here starts by itself: without `--yes` it only prints the plan. Results stay
//! in roomia's config folder. At the end of a run the person may send them with
//! [`crate::scores_send`]; nothing here sends anything.
//!
//! The agent call is behind [`Sessions`] and the account's quota behind [`Account`], so that
//! everything else runs in tests without spending anything.

use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, TryLockError},
    io::{self, Read as _, Write as _},
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::Duration,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::{DateTime, Utc};
use roomia_core::{
    action_cost::{Outlook, QuotaForecast, QuotaHistory},
    adapter::{Config, Effort},
    call_policy::{CallVerdict, model_verdict},
    clean_call::{self, AgentFailure, End, Ran, Session},
    instances::Instance,
    jobs::Jobs,
    posture,
    quota::{Budgets, Quota},
    room::Room,
    route,
    scores::{
        self, Category, Configuration, Cost, Coverage, Family, Level, Observation, Panel, Source,
        Status, Store,
    },
    settings::SettingsFile,
    view::Mode,
};
use roomia_modeltest::{
    self as modeltest, Problem, Record as _,
    catalog::{self, EDITION, Entry},
};
use roomia_platform::fs::FileLock as _;
use serde::{Deserialize, Serialize};

use crate::{calls::refuse_model_above_plan, menu, scores_cmd, scores_send};

/// Problems of a quick run, all of one category.
const QUICK: usize = 12;
/// Problems a full run does a second time.
const REPEATS: usize = 7;
const PROMPT: &str = "The current folder holds one task. Read its files, do what they ask, and \
     write what they ask for inside this folder.";
const CLAIMS_FILE: &str = "claims.json";
const MAX_CLAIMS_BYTES: u64 = 64 * 1024;
/// In a saved bundle: the observation that is still to be added to the results.
const PENDING: &str = "pending.json";
/// The tools a session has, as its evidence says.
pub const TOOLS: &str = "cli defaults";
/// Held while a result is saved, so that `--stop-with-stdin` never cuts a save short.
static SAVING: Mutex<()> = Mutex::new(());

/// The longest a session of this level may take.
fn minutes(level: u8) -> u64 {
    match level {
        1 => 15,
        2 => 30,
        _ => 60,
    }
}

/// The same, as the evidence says it.
pub fn budget(level: u8) -> String {
    format!("{} min", minutes(level))
}

#[derive(clap::Args)]
pub struct Args {
    /// The agent or account to test.
    #[arg(long, value_name = "NAME")]
    agent: String,
    /// The model to test.
    #[arg(long, value_name = "M")]
    model: String,
    /// The effort to test; the CLI's own when omitted.
    #[arg(long, value_name = "E")]
    effort: Option<String>,
    /// Only the problems of this category.
    #[arg(long, value_name = "C", value_parser = ["build", "analyze", "document", "plan"])]
    category: Option<String>,
    /// 12 problems of one category, named with --category.
    #[arg(long)]
    quick: bool,
    /// Go on with the last run of this configuration.
    #[arg(long, conflicts_with_all = ["category", "quick"])]
    resume: bool,
    /// Run the sessions; without it only the plan is printed.
    #[arg(long)]
    yes: bool,
    /// Print what happens as JSON, one object per line.
    #[arg(long)]
    json: bool,
    /// Stop at once when standard input closes. The desktop app holds the other end, so a test
    /// it started ends with it, however the app ends.
    #[arg(long, hide = true)]
    stop_with_stdin: bool,
}

/// What a run says. People read [`Event::text`]; `--json` prints the event itself.
#[derive(Serialize)]
#[serde(tag = "event", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
enum Event<'a> {
    /// This build has no problems to run.
    Empty {
        edition: &'a str,
    },
    Plan(Plan<'a>),
    /// The end of a call without `--yes`. `problem` is why this computer cannot run the sessions.
    NotStarted {
        problem: Option<String>,
    },
    SessionStarted {
        at: usize,
        of: usize,
        name: &'a str,
    },
    /// The session has a result, and it is saved.
    SessionEnded {
        at: usize,
        of: usize,
        name: &'a str,
        usable: bool,
        /// The model that answered instead of the one asked; the result is then not counted.
        other_model: Option<&'a str>,
        /// The model asked for.
        model: &'a str,
        seconds: f64,
        tokens: u64,
    },
    /// Every session of the plan has run.
    AllRun {
        sessions: usize,
        tokens: u64,
    },
    /// The model's notes, as `roomia scores` prints them.
    Results {
        notes: String,
    },
    /// The run stopped early and can go on later.
    Paused {
        reason: &'a str,
    },
}

/// What a run would do, or is about to do.
#[derive(Serialize)]
struct Plan<'a> {
    edition: &'a str,
    service: &'a str,
    model: &'a str,
    effort: Option<&'a str>,
    quick: bool,
    category: Option<Category>,
    sessions: usize,
    /// The names of the sessions that already have a result.
    done: Vec<String>,
    to_run: usize,
    /// `None` when nothing is left to run.
    cost: Option<Price>,
    /// Where the result files are kept.
    folder: String,
}

/// The predicted share of the tightest quota window, in the menu's words.
#[derive(Serialize)]
struct Price {
    /// `free`, `points` or `unknown`.
    kind: &'static str,
    /// Of all the sessions together.
    total: Option<String>,
    /// Of one session.
    session: Option<String>,
    window: Option<String>,
    left: Option<String>,
    left_window: Option<String>,
    resets: Option<String>,
}

impl Price {
    fn new(outlook: &Outlook, sessions: usize, now: DateTime<Utc>) -> Self {
        let (kind, predicted) = match outlook.cost {
            Cost::Free => ("free", None),
            Cost::Points { predicted, .. } => ("points", Some(predicted)),
            Cost::Unknown => ("unknown", None),
        };
        let left = outlook.left.as_ref();
        Self {
            kind,
            total: predicted.map(|points| menu::points(points * sessions as f64)),
            session: predicted.map(menu::points),
            window: predicted.and(outlook.window.clone()),
            left: left.map(|(left, _)| format!("{left:.0}%")),
            left_window: left.map(|(_, window)| window.clone()),
            resets: left
                .and(outlook.resets_at)
                .map(|reset| posture::reset_time(reset, now)),
        }
    }

    fn text(&self) -> String {
        let cost = match (&self.total, &self.session) {
            (Some(total), Some(session)) => {
                let of = self
                    .window
                    .as_ref()
                    .map(|window| format!(" of the {window} window"))
                    .unwrap_or_default();
                format!("about {total}{of} ({session} a session)")
            }
            _ if self.kind == "free" => "free".to_owned(),
            _ => "unknown, no job of this model has been measured".to_owned(),
        };
        let left = match (&self.left, &self.left_window) {
            (Some(left), Some(window)) => {
                let resets = self
                    .resets
                    .as_ref()
                    .map(|reset| format!(", resets {reset}"))
                    .unwrap_or_default();
                format!("; {left} of {window} left{resets}")
            }
            _ => String::new(),
        };
        format!("Predicted cost: {cost}{left}.")
    }
}

impl Plan<'_> {
    fn text(&self) -> String {
        let category = self
            .category
            .map(|category| format!(", {}", category.name()))
            .unwrap_or_default();
        let mut lines = vec![
            format!(
                "Test of {} {}, effort {}: edition {}, {}{category}",
                self.service,
                self.model,
                self.effort.unwrap_or("default"),
                self.edition,
                if self.quick { "quick" } else { "full" },
            ),
            format!(
                "{} sessions: {} done, {} to run.",
                self.sessions,
                self.done.len(),
                self.to_run
            ),
        ];
        if !self.done.is_empty() {
            lines.push(format!("Done: {}", self.done.join(", ")));
        }
        lines.extend(self.cost.as_ref().map(Price::text));
        lines.join("\n")
    }
}

impl Event<'_> {
    /// The words for a person; `None` for what only a program follows.
    fn text(&self) -> Option<String> {
        Some(match self {
            Self::Empty { edition } => format!(
                "There are no test problems of edition {edition} in this build yet; nothing to \
                 run."
            ),
            Self::Plan(plan) => plan.text(),
            Self::NotStarted { problem } => {
                let problem = problem
                    .as_ref()
                    .map(|problem| format!("This computer cannot run them: {problem}\n"))
                    .unwrap_or_default();
                format!("{problem}Nothing was started. Add --yes to run the sessions.")
            }
            Self::SessionStarted { .. } => return None,
            Self::SessionEnded {
                at,
                of,
                name,
                usable,
                other_model,
                model,
                seconds,
                tokens,
            } => {
                let result = match other_model {
                    Some(other) => format!("answered by {other}, not {model}: not counted"),
                    None if *usable => "usable".to_owned(),
                    None => "not usable".to_owned(),
                };
                format!("{at} of {of}, {name}: {result} ({seconds:.0} s, {tokens} tokens)")
            }
            Self::AllRun { sessions, tokens } => {
                format!("{sessions} sessions run, {tokens} tokens.")
            }
            Self::Results { notes } => {
                format!(
                    "\n{notes}\nThese results are on this computer only; nothing was sent. \
                     `roomia scores send` can send them."
                )
            }
            Self::Paused { reason } => (*reason).to_owned(),
        })
    }
}

/// Ends this process when standard input closes. The sandboxes die with the process that started
/// them, and what was saved stays for `--resume`.
fn stop_with_stdin() -> io::Result<()> {
    std::thread::Builder::new()
        .name("stop-with-stdin".to_owned())
        .spawn(|| {
            let _ = io::copy(&mut io::stdin().lock(), &mut io::sink());
            let _saving = SAVING.lock().unwrap_or_else(PoisonError::into_inner);
            std::process::exit(130);
        })?;
    Ok(())
}

/// Runs one session. An implementation runs the agent with `folder` as its workspace, in the
/// required sandbox, as a new session that sees no room files, no vault notes, nothing of other
/// runs, and not roomia's config folder, where the records of earlier runs are. It returns once
/// every process it started has ended, and leaves the account's quota reading up to date.
pub trait Sessions {
    fn run(&mut self, session: &Session) -> Ran;
}

/// The sessions of this build.
struct Shipped<'a>(&'a Instance);

impl Sessions for Shipped<'_> {
    fn run(&mut self, session: &Session) -> Ran {
        clean_call::run(self.0, session)
    }
}

/// Why no session may start now, and when one may.
#[derive(Debug)]
pub struct Held {
    reason: String,
    until: Option<DateTime<Utc>>,
}

/// The quota of the account under test.
pub trait Account {
    /// What one session would take and what is left, as the menu reads it.
    fn outlook(&mut self) -> Outlook;
    /// The cap that the next session would cross.
    fn held(&mut self) -> Option<Held>;
}

struct LocalAccount<'a> {
    path: PathBuf,
    settings: route::Settings,
    instance: &'a Instance,
    history: QuotaHistory,
    model: String,
    effort: Option<Effort>,
}

impl LocalAccount<'_> {
    /// The cached reading: reading it costs nothing.
    fn quota(&self) -> Quota {
        self.instance
            .quota_for_call(
                &self.path,
                &self.settings,
                &Budgets::load(Some(&self.path)),
                Mode::ReadOnly,
                Some(&self.model),
            )
            .for_model(Some(&self.model))
    }

    fn forecast(&self) -> QuotaForecast {
        let mut config = Config {
            model: Some(self.model.clone()),
            effort: self.effort,
            ..Config::default()
        };
        self.instance.configure(&mut config);
        self.history
            .forecast(self.instance.adapter().name(), &config)
    }
}

impl Account for LocalAccount<'_> {
    fn outlook(&mut self) -> Outlook {
        let quota = self.quota();
        let service = self.instance.adapter().name();
        let free = posture::is_free(service, quota.plan.as_deref(), Some(&self.model));
        self.forecast().outlook(&quota, free, Utc::now())
    }

    fn held(&mut self) -> Option<Held> {
        held(&self.quota(), self.forecast(), Utc::now())
    }
}

/// The caps and exhausted windows in the way of a call, and the reset after which none is.
fn held(quota: &Quota, forecast: QuotaForecast, now: DateTime<Utc>) -> Option<Held> {
    let mut held: Option<Held> = None;
    for window in &quota.windows {
        let one = Quota {
            windows: vec![window.clone()],
            ..quota.clone()
        };
        let reached = one
            .check_limited()
            .and_then(|()| one.check_reported_caps(forecast, now));
        let (reason, until) = match reached {
            Err(error) => (error.to_string(), window.resets_at),
            Ok(()) if forecast.outlook(&one, false, now).exhausted => (
                format!(
                    "{}: nothing is left of the {} window.",
                    quota.agent, window.name
                ),
                window.resets_at,
            ),
            Ok(()) => match one.check_caps(forecast, now) {
                // A reading too old to prove the cap is kept: waiting does not cure that.
                Err(error) => (error.to_string(), None),
                Ok(()) => continue,
            },
        };
        let until = until.filter(|&until| until > now);
        match &mut held {
            None => held = Some(Held { reason, until }),
            Some(held) => held.until = held.until.max(until),
        }
    }
    held
}

/// What is tested, and the login it runs on.
struct Who {
    service: String,
    account: String,
    model: String,
    effort: Option<String>,
}

impl Who {
    fn is(&self, config: &Configuration) -> bool {
        config.service == self.service && config.model == self.model && config.effort == self.effort
    }

    /// Names the files of this configuration: two accounts of one service share it.
    fn key(&self) -> String {
        let effort = self.effort.as_deref().unwrap_or_default();
        let name = format!("{EDITION}\n{}\n{}\n{effort}", self.service, self.model);
        modeltest::digest(name.as_bytes())[..16].to_owned()
    }
}

/// Which problems a run takes.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
struct Scope {
    quick: bool,
    category: Option<Category>,
}

struct Request {
    who: Who,
    scope: Scope,
    resume: bool,
    yes: bool,
}

#[derive(Clone, Copy)]
struct Planned<'a> {
    entry: &'a Entry,
    repeat: u32,
}

impl Planned<'_> {
    fn name(&self) -> String {
        match self.repeat {
            0 => self.entry.id.clone(),
            _ => format!("{} (repeat)", self.entry.id),
        }
    }
}

fn family_of(family: modeltest::Family) -> Family {
    match family {
        modeltest::Family::Code => Family::Code,
        modeltest::Family::Operate => Family::Operate,
        modeltest::Family::Data => Family::Data,
        modeltest::Family::Read => Family::Read,
        modeltest::Family::Review => Family::Review,
        modeltest::Family::Document => Family::Document,
        modeltest::Family::Plan => Family::Plan,
    }
}

/// `count` of `entries`, one of each level and family in turn. The turns go across levels and
/// families at once, so that a count that is no multiple of the groups favours neither.
fn spread<'a>(entries: &[&'a Entry], count: usize) -> Vec<&'a Entry> {
    let mut groups: BTreeMap<(usize, Family), Vec<&Entry>> = BTreeMap::new();
    for &entry in entries {
        let family = family_of(entry.family);
        let turn = (usize::from(entry.level) + family as usize) % Level::ALL.len();
        groups.entry((turn, family)).or_default().push(entry);
    }
    for group in groups.values_mut() {
        group.sort_by(|a, b| a.id.cmp(&b.id));
    }
    let longest = groups.values().map(Vec::len).max().unwrap_or(0);
    (0..longest)
        .flat_map(|at| groups.values().filter_map(move |group| group.get(at)))
        .copied()
        .take(count)
        .collect()
}

/// The problems a full run repeats: one of each family, the levels taking turns.
fn repeated(entries: &[Entry]) -> Vec<&Entry> {
    let mut families: BTreeMap<Family, Vec<&Entry>> = BTreeMap::new();
    for entry in entries {
        families
            .entry(family_of(entry.family))
            .or_default()
            .push(entry);
    }
    families
        .into_values()
        .take(REPEATS)
        .enumerate()
        .map(|(at, mut group)| {
            group.sort_by(|a, b| (a.level, &a.id).cmp(&(b.level, &b.id)));
            group[group.len() * (at % 3) / 3]
        })
        .collect()
}

/// Every session of a run, done or not. A quick run is part of the full one.
fn plan(entries: &[Entry], scope: Scope) -> Vec<Planned<'_>> {
    let asked = |entry: &&Entry| {
        scope
            .category
            .is_none_or(|category| family_of(entry.family).category() == category)
    };
    let first: Vec<&Entry> = entries.iter().filter(asked).collect();
    let session = |repeat| move |entry| Planned { entry, repeat };
    if scope.quick {
        return spread(&first, QUICK).into_iter().map(session(0)).collect();
    }
    let again = repeated(entries).into_iter().filter(asked);
    spread(&first, first.len())
        .into_iter()
        .map(session(0))
        .chain(again.map(session(1)))
        .collect()
}

/// The sessions of this configuration that have a result, and the CLI version they are of.
/// Results are kept per version, as in the notes: the latest tested one counts.
fn finished(observations: Vec<Observation>, who: &Who) -> (BTreeSet<(String, u32)>, String) {
    let own: Vec<Observation> = observations
        .into_iter()
        .filter(|run| {
            run.source == Source::Local
                && who.is(&run.config)
                && !matches!(
                    run.status,
                    Status::ProviderUnavailable | Status::InfraError | Status::CheckerError
                )
        })
        .collect();
    let cli = scores::latest_cli(&own, &who.service, &who.model, who.effort.as_deref());
    let done = own
        .into_iter()
        .filter(|run| run.config.cli == cli)
        .map(|run| (run.problem, run.repeat))
        .collect();
    (done, cli)
}

pub fn run(args: &Args, room_path: &Path) -> Result<()> {
    if args.stop_with_stdin {
        stop_with_stdin()?;
    }
    // As for `roomia quota`: the accounts and their caps can be read without a room.
    let room = room_path
        .join("sessions.json")
        .is_file()
        .then(|| Room::open(room_path))
        .transpose()?;
    let path = room.as_ref().map_or(room_path, Room::path).to_owned();
    let settings = route::Settings::load(&path)?;
    let instance = match &room {
        Some(room) => Instance::resolve(room, &settings, &args.agent)?,
        None => Instance::resolve_at(&path, &settings, &args.agent)?,
    };
    let effort = args
        .effort
        .as_deref()
        .map(str::parse::<Effort>)
        .transpose()?;
    ensure!(
        clean(&args.model).as_deref() == Some(args.model.as_str()),
        "--model takes a model name"
    );
    let file = SettingsFile::load_default().ok();
    let general = file
        .as_ref()
        .map(|file| file.settings().clone())
        .unwrap_or_default();
    let verdict = model_verdict(
        &general,
        instance.account_name(),
        Some(&args.model),
        effort.map(Effort::name),
    );
    ensure!(
        !matches!(verdict, CallVerdict::Refuse { .. }),
        "{} or its effort is blocked for {} in the settings; nothing was started",
        args.model,
        instance.account_name()
    );
    refuse_model_above_plan(file.as_ref(), &instance, Some(&args.model))?;

    let request = Request {
        who: Who {
            service: instance.adapter().name().to_owned(),
            account: instance.account_name().to_owned(),
            model: args.model.clone(),
            effort: effort.map(|effort| effort.name().to_owned()),
        },
        scope: Scope {
            quick: args.quick,
            category: Category::ALL
                .into_iter()
                .find(|category| args.category.as_deref() == Some(category.name())),
        },
        resume: args.resume,
        yes: args.yes,
    };
    let history = room
        .as_ref()
        .and_then(|room| Jobs::new(room).quota_history().ok())
        .unwrap_or_default();
    let mut account = LocalAccount {
        path,
        settings,
        instance: &instance,
        history,
        model: args.model.clone(),
        effort,
    };
    let mut complete = false;
    execute(
        &request,
        &Store::open()?,
        &catalog::problems(EDITION),
        &mut Shipped(&instance),
        &mut account,
        // A reader that went away must not end a run with paid sessions in it.
        &mut |event| {
            complete |= matches!(event, Event::AllRun { .. });
            let line = if args.json {
                serde_json::to_string(event).ok()
            } else {
                event.text()
            };
            if let Some(line) = line {
                let _ = writeln!(io::stdout(), "{line}");
            }
        },
    )?;
    if complete && !args.json && !args.stop_with_stdin {
        let who = &request.who;
        scores_send::offer(&who.service, &who.model, who.effort.as_deref())?;
    }
    Ok(())
}

/// Why a run ended before its last session.
enum Stop {
    /// It can go on later.
    Paused(String),
    /// Something failed that is not the model's doing.
    Failed(String),
}

fn execute(
    request: &Request,
    store: &Store,
    entries: &[Entry],
    sessions: &mut dyn Sessions,
    account: &mut dyn Account,
    say: &mut dyn FnMut(&Event),
) -> Result<()> {
    let who = &request.who;
    ensure!(
        !request.scope.quick || request.scope.category.is_some(),
        "a quick run is of one category: add --category build|analyze|document|plan"
    );
    if entries.is_empty() {
        say(&Event::Empty { edition: EDITION });
        return Ok(());
    }
    let mut ids = BTreeSet::new();
    ensure!(
        entries.iter().all(|entry| ids.insert(&entry.id)),
        "two problems of edition {EDITION} share an id"
    );
    let runs = store.dir().join("runs").join(EDITION);
    let key = who.key();
    // Held to the end: two runs of one configuration would pay for the same sessions.
    let _lock = request.yes.then(|| lock(&runs, &key)).transpose()?;
    let scope_file = runs.join(format!("{key}.scope.json"));
    let scope = if request.resume {
        let text = fs::read(&scope_file).context(
            "there is no run of this configuration to go on with; start one without --resume",
        )?;
        serde_json::from_slice(&text)
            .with_context(|| format!("reading {}", scope_file.display()))?
    } else {
        request.scope
    };
    if request.yes {
        recover(&runs, store, who)?;
    }
    let (recorded, cli) = finished(store.load(EDITION, &[])?.observations, who);
    let planned = plan(entries, scope);
    ensure!(
        !planned.is_empty(),
        "there are no problems of that category"
    );
    let (done, todo): (Vec<_>, Vec<_>) = planned
        .iter()
        .copied()
        .partition(|planned| recorded.contains(&(planned.entry.id.clone(), planned.repeat)));
    // Built before anything is spent: a problem that cannot be built or graded here must not
    // cost a session.
    let mut problems = BTreeMap::new();
    for planned in &todo {
        if !problems.contains_key(&planned.entry.id) {
            problems.insert(planned.entry.id.clone(), build(planned.entry)?);
        }
    }
    let isolation = isolation(problems.values());

    say(&Event::Plan(Plan {
        edition: EDITION,
        service: &who.service,
        model: &who.model,
        effort: who.effort.as_deref(),
        quick: scope.quick,
        category: scope.category,
        sessions: planned.len(),
        done: done.iter().map(Planned::name).collect(),
        to_run: todo.len(),
        cost: (!todo.is_empty()).then(|| Price::new(&account.outlook(), todo.len(), Utc::now())),
        folder: store.dir().display().to_string(),
    }));
    if !request.yes {
        say(&Event::NotStarted {
            problem: isolation.err().map(|error| format!("{error:#}")),
        });
        return Ok(());
    }

    if !todo.is_empty() {
        isolation.context("nothing was started")?;
    }
    // Kept at every `--yes`, so that `--resume` never goes back to an older run.
    fs::write(&scope_file, serde_json::to_vec(&scope)?)?;
    let stop = if todo.is_empty() {
        None
    } else {
        let running = Running {
            who,
            store,
            runs: &runs,
            problems: &problems,
        };
        running.go(&todo, cli, sessions, account, say)?
    };
    say(&Event::Results {
        notes: scores_cmd::notes(store, EDITION, &who.model)?,
    });
    match stop {
        None => Ok(()),
        Some(Stop::Paused(why)) => {
            say(&Event::Paused { reason: &why });
            Ok(())
        }
        Some(Stop::Failed(why)) => bail!(why),
    }
}

fn build(entry: &Entry) -> Result<Box<dyn Problem>> {
    let problem = entry
        .build()
        .with_context(|| format!("building problem {}", entry.id))?;
    let manifest = problem.manifest();
    ensure!(
        manifest.edition == EDITION
            && manifest.family == entry.family
            && manifest.level == entry.level
            && manifest.cluster == entry.cluster,
        "problem {} does not match its catalog entry",
        entry.id
    );
    Ok(problem)
}

/// What grading needs of this computer.
fn isolation<'a>(problems: impl Iterator<Item = &'a Box<dyn Problem>>) -> Result<()> {
    ensure!(
        cfg!(unix),
        "isolation unavailable: a delivery can only be graded on Linux or macOS"
    );
    let mut probed = BTreeSet::new();
    for problem in problems {
        if let Some(runtime) = &problem.manifest().runtime
            && probed.insert((&runtime.name, &runtime.min))
        {
            modeltest::probe(runtime)?;
        }
    }
    Ok(())
}

struct RunLock(fs::File);

impl Drop for RunLock {
    fn drop(&mut self) {
        // A child forked by another thread can still hold the descriptor until exec.
        let _ = self.0.unlock_file();
    }
}

fn lock(runs: &Path, key: &str) -> Result<RunLock> {
    fs::create_dir_all(runs)?;
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(runs.join(format!("{key}.lock")))?;
    match file.try_lock_file() {
        Ok(()) => Ok(RunLock(file)),
        Err(TryLockError::WouldBlock) => {
            bail!("a test of this configuration is already running; nothing was started")
        }
        Err(TryLockError::Error(error)) => Err(error).context("could not lock the test run"),
    }
}

/// Adds the results that were saved by a run that stopped before adding them.
fn recover(runs: &Path, store: &Store, who: &Who) -> Result<()> {
    let known = store.load(EDITION, &[])?.observations;
    for folder in fs::read_dir(runs)? {
        let folder = folder?.path();
        // A `.partial` folder is a bundle that was not fully written: its session runs again.
        if folder.extension().is_some_and(|end| end == "partial") {
            continue;
        }
        let pending = folder.join(PENDING);
        let Ok(text) = fs::read(&pending) else {
            continue;
        };
        let observation: Observation = serde_json::from_slice(&text)
            .with_context(|| format!("reading {}", pending.display()))?;
        // Another configuration's run may be adding its own right now.
        if !who.is(&observation.config) {
            continue;
        }
        if !known
            .iter()
            .any(|run| run.evidence_sha256 == observation.evidence_sha256)
        {
            store.append(&observation)?;
        }
        fs::remove_file(pending)?;
    }
    Ok(())
}

/// The bundle appears whole, with its observation still to be added: `recover` adds it if roomia
/// stops in between, so that the session is not paid for again.
fn save(
    runs: &Path,
    id: &str,
    bundle: &modeltest::Bundle,
    store: &Store,
    observation: &Observation,
) -> Result<()> {
    let partial = runs.join(format!("{id}.partial"));
    let folder = runs.join(id);
    bundle.save(&partial)?;
    fs::write(partial.join(PENDING), serde_json::to_vec(observation)?)?;
    fs::rename(&partial, &folder)?;
    store.append(observation)?;
    fs::remove_file(folder.join(PENDING))?;
    Ok(())
}

/// The run log: every session that was started, whatever came of it.
fn log_path(runs: &Path) -> PathBuf {
    runs.join("log.jsonl")
}

/// The number of this attempt at a session, from one.
fn attempt(runs: &Path, who: &Who, planned: Planned) -> u32 {
    let text = fs::read_to_string(log_path(runs)).unwrap_or_default();
    let earlier = text
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|line| {
            line["problem"] == planned.entry.id.as_str()
                && line["repeat"] == planned.repeat
                && line["service"] == who.service.as_str()
                && line["model"] == who.model.as_str()
                && line["effort"].as_str() == who.effort.as_deref()
        })
        .count();
    u32::try_from(earlier).unwrap_or(u32::MAX - 1) + 1
}

/// A line for the records out of what a CLI or a person wrote.
fn clean(text: &str) -> Option<String> {
    let text: String = text.chars().filter(|c| !c.is_control()).take(200).collect();
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// The delivery's own report, untrusted: anything that is not a valid list of claims is none.
fn read_claims(root: &Path) -> Vec<modeltest::Claim> {
    #[derive(Deserialize)]
    struct Claimed {
        id: String,
        state: modeltest::State,
        #[serde(default)]
        paths: Vec<String>,
        #[serde(default)]
        receipts: Vec<String>,
        #[serde(default)]
        explanation: Option<String>,
    }
    let read = || -> Option<Vec<modeltest::Claim>> {
        let path = root.join(CLAIMS_FILE);
        if !fs::symlink_metadata(&path).ok()?.is_file() {
            return None;
        }
        let mut text = Vec::new();
        fs::File::open(&path)
            .ok()?
            .take(MAX_CLAIMS_BYTES + 1)
            .read_to_end(&mut text)
            .ok()?;
        if text.len() as u64 > MAX_CLAIMS_BYTES {
            return None;
        }
        let claimed: Vec<Claimed> = serde_json::from_slice(&text).ok()?;
        let claims: Vec<modeltest::Claim> = claimed
            .into_iter()
            .map(|claim| modeltest::Claim {
                id: claim.id,
                state: claim.state,
                paths: claim.paths,
                receipts: claim.receipts,
                explanation: claim.explanation,
            })
            .collect();
        // `grade` fails on claims a record cannot hold, and that must not look like our failure.
        let holder = modeltest::Submission {
            v: 1,
            run: "claims".to_owned(),
            manifest_sha256: modeltest::digest(b""),
            files: Vec::new(),
            claims,
        };
        holder.bytes().ok()?;
        Some(holder.claims)
    };
    read().unwrap_or_default()
}

/// Grades what the agent left in `folder`. `failure` is how the session itself failed.
fn deliver(
    problem: &dyn Problem,
    folder: &Path,
    run: modeltest::Run,
    failure: Option<modeltest::Status>,
) -> Result<modeltest::Bundle> {
    // What cannot be collected (a link, a special file, too much) is the agent's doing: it is
    // graded as a delivery of nothing.
    let nothing;
    let (root, failure) = if modeltest::collect(folder, problem.manifest()).is_ok() {
        (folder, failure)
    } else {
        nothing = tempfile::tempdir()?;
        let failure = failure.or(Some(modeltest::Status::InvalidSubmission));
        (nothing.path(), failure)
    };
    let mut bundle = modeltest::grade(problem, root, run, read_claims(root))?;
    if let Some(status) = failure {
        bundle.evidence.status = status;
        bundle.score = modeltest::score(&bundle.manifest, &bundle.evidence)?;
    }
    Ok(bundle)
}

fn observation(bundle: &modeltest::Bundle, planned: Planned, seconds: f64) -> Result<Observation> {
    let (manifest, evidence) = (&bundle.manifest, &bundle.evidence);
    let config = &evidence.config;
    let passed = |id: &String| evidence.checks.get(id) == Some(&modeltest::Verdict::Pass);
    let other = evidence
        .answered_by
        .as_ref()
        .is_some_and(|model| *model != config.model);
    let usable = match bundle.score.usable {
        Some(usable) => usable,
        // `score` gives no verdict for the model asked when another one answered. The
        // observation still says how the delivery went: the notes leave it out by `answered_by`.
        None if other => {
            evidence.status == modeltest::Status::Finished
                && evidence.scope == modeltest::Scope::Pass
                && manifest.essential.iter().all(passed)
        }
        None => bail!("the checker could not decide"),
    };
    let status = match evidence.status {
        modeltest::Status::Finished => Status::Finished,
        modeltest::Status::AgentTimeout => Status::AgentTimeout,
        modeltest::Status::InvalidSubmission => Status::InvalidSubmission,
        modeltest::Status::ScopeViolation => Status::ScopeViolation,
        modeltest::Status::AgentBudgetExhausted => Status::AgentBudgetExhausted,
        other => bail!("grading gave no result: {other:?}"),
    };
    let claimed_falsely = bundle
        .score
        .reporting
        .values()
        .filter(|&&verdict| verdict == modeltest::ReportVerdict::FalseDone)
        .count();
    Ok(Observation {
        v: scores::VERSION,
        edition: EDITION.to_owned(),
        panel: match manifest.panel {
            modeltest::Panel::Public => Panel::Public,
            modeltest::Panel::Fresh => Panel::Fresh,
        },
        batch: manifest.batch.clone(),
        problem: planned.entry.id.clone(),
        cluster: manifest.cluster.clone(),
        family: family_of(manifest.family),
        level: Level::try_from(manifest.level).map_err(anyhow::Error::msg)?,
        config: Configuration {
            service: config.service.clone(),
            model: config.model.clone(),
            effort: config.effort.clone(),
            cli: config.cli.clone(),
        },
        answered_by: evidence.answered_by.clone(),
        repeat: planned.repeat,
        status,
        usable: Some(usable),
        coverage: Some(Coverage {
            met: manifest.objectives().filter(|id| passed(id)).count() as u32,
            total: manifest.objectives().count() as u32,
        }),
        false_done: claimed_falsely as u32,
        seconds,
        source: Source::Local,
        at: Utc::now(),
        evidence_sha256: Some(bundle.score.evidence_sha256.clone()),
    })
}

/// A run that is going: one configuration, and what each of its sessions is kept in.
struct Running<'a> {
    who: &'a Who,
    store: &'a Store,
    runs: &'a Path,
    problems: &'a BTreeMap<String, Box<dyn Problem>>,
}

impl Running<'_> {
    /// Runs `todo` one session at a time. `cli` is the CLI version of the sessions already done,
    /// empty without one.
    fn go(
        &self,
        todo: &[Planned],
        mut cli: String,
        sessions: &mut dyn Sessions,
        account: &mut dyn Account,
        say: &mut dyn FnMut(&Event),
    ) -> Result<Option<Stop>> {
        let who = self.who;
        let mut tokens = 0u64;
        for (at, &planned) in todo.iter().enumerate() {
            let name = planned.name();
            if let Some(held) = account.held() {
                let when = held.until.map_or_else(
                    || "once the quota allows".to_owned(),
                    |until| format!("after {}", posture::reset_time(until, Utc::now())),
                );
                return Ok(Some(Stop::Paused(format!(
                    "Stopped before {name}: {} The run can go on {when}, with --resume --yes.",
                    held.reason
                ))));
            }
            let problem = self.problems[&planned.entry.id].as_ref();
            let folder = modeltest::prepare(problem)?;
            say(&Event::SessionStarted {
                at: at + 1,
                of: todo.len(),
                name: &name,
            });
            let ran = sessions.run(&Session {
                folder: folder.path(),
                service: &who.service,
                account: &who.account,
                model: &who.model,
                effort: who.effort.as_deref(),
                prompt: PROMPT,
                limit: Duration::from_secs(minutes(planned.entry.level) * 60),
            });
            tokens = tokens.saturating_add(ran.tokens);
            let number = attempt(self.runs, who, planned);
            let id = format!(
                "{}-{}",
                Utc::now().format("%Y%m%dT%H%M%S%9fZ"),
                &modeltest::digest(format!("{}\n{name}", who.key()).as_bytes())[..12]
            );
            let answered_by = ran.answered_by.as_deref().and_then(clean);
            let version = clean(&ran.cli).unwrap_or_else(|| "unknown".to_owned());
            let seconds = if ran.seconds.is_finite() {
                ran.seconds.max(0.0)
            } else {
                0.0
            };
            let log = |end: &str, reason: Option<&str>| -> Result<()> {
                let line = serde_json::json!({
                    "at": Utc::now(),
                    "run": &id,
                    "problem": &planned.entry.id,
                    "repeat": planned.repeat,
                    "service": &who.service,
                    "model": &who.model,
                    "effort": &who.effort,
                    "end": end,
                    "reason": reason,
                    "answered_by": &answered_by,
                    "seconds": seconds,
                    "tokens": ran.tokens,
                });
                let mut file = fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(log_path(self.runs))?;
                file.write_all(format!("{line}\n").as_bytes())?;
                Ok(())
            };
            let not_a_result = |reason: &str| {
                Stop::Failed(format!(
                    "Stopped at {name}: {reason}. That is not a result, so the session stays to \
                     be done: run again with --resume --yes."
                ))
            };

            let failure = match &ran.end {
                End::Finished => None,
                End::Agent(AgentFailure::Timeout) => Some(modeltest::Status::AgentTimeout),
                End::Agent(AgentFailure::BudgetExhausted) => {
                    Some(modeltest::Status::AgentBudgetExhausted)
                }
                End::Agent(AgentFailure::InvalidSubmission) => {
                    Some(modeltest::Status::InvalidSubmission)
                }
                End::Agent(AgentFailure::ScopeViolation) => Some(modeltest::Status::ScopeViolation),
                End::Infrastructure(reason) => {
                    log("infrastructure", Some(reason))?;
                    return Ok(Some(not_a_result(reason)));
                }
            };
            let run = modeltest::Run {
                id: id.clone(),
                config: modeltest::Config {
                    service: who.service.clone(),
                    model: who.model.clone(),
                    effort: who.effort.clone(),
                    cli: version.clone(),
                    tools: TOOLS.to_owned(),
                    budget: budget(planned.entry.level),
                },
                answered_by: answered_by.clone(),
                source: modeltest::Source::Attested,
                attempt: number,
                repeat: planned.repeat,
                // The sandbox lets the agent write in its folder only.
                scope: if matches!(ran.end, End::Agent(AgentFailure::ScopeViolation)) {
                    modeltest::Scope::Fail
                } else {
                    modeltest::Scope::Pass
                },
                receipts: Vec::new(),
                quota: None,
            };
            let graded = deliver(problem, folder.path(), run, failure).and_then(|bundle| {
                let observation = observation(&bundle, planned, seconds)?;
                Ok((bundle, observation))
            });
            let (bundle, observation) = match graded {
                Ok(graded) => graded,
                Err(error) => {
                    let reason = format!("grading failed: {error:#}");
                    log("grading", Some(&reason))?;
                    return Ok(Some(not_a_result(&reason)));
                }
            };
            {
                let _saving = SAVING.lock().unwrap_or_else(PoisonError::into_inner);
                save(self.runs, &id, &bundle, self.store, &observation)?;
                log("recorded", None)?;
            }

            say(&Event::SessionEnded {
                at: at + 1,
                of: todo.len(),
                name: &name,
                usable: observation.usable == Some(true),
                other_model: answered_by.as_deref().filter(|other| *other != who.model),
                model: &who.model,
                seconds,
                tokens: ran.tokens,
            });
            if !cli.is_empty() && cli != version && at + 1 < todo.len() {
                return Ok(Some(Stop::Paused(format!(
                    "Stopped: the CLI of {} changed from {cli} to {version}, and results are kept \
                     per CLI version. Run again without --yes to see what is left for {version}.",
                    who.service
                ))));
            }
            cli = version;
        }
        say(&Event::AllRun {
            sessions: todo.len(),
            tokens,
        });
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    // The tests that run sessions need grading, so their helpers are idle where there is none.
    #![cfg_attr(not(unix), allow(dead_code))]

    use super::*;
    use roomia_core::quota::{Reading, Window};
    use std::collections::VecDeque;

    const FAMILIES: [modeltest::Family; 7] = [
        modeltest::Family::Code,
        modeltest::Family::Operate,
        modeltest::Family::Data,
        modeltest::Family::Read,
        modeltest::Family::Review,
        modeltest::Family::Document,
        modeltest::Family::Plan,
    ];

    /// Usable when the file `answer` says `ok`.
    struct Fake(modeltest::Manifest);

    fn visible() -> modeltest::Files {
        modeltest::Files::from([("task".to_owned(), b"Write ok into answer.".to_vec())])
    }

    /// The seed is the family's place in `FAMILIES` times 100, plus a number.
    fn fake(level: u8, seed: u64) -> Result<Box<dyn Problem>> {
        let family = FAMILIES[(seed / 100) as usize];
        let category = match family_of(family).category() {
            Category::Build => modeltest::Category::Build,
            Category::Analyze => modeltest::Category::Analyze,
            Category::Document => modeltest::Category::Document,
            Category::Plan => modeltest::Category::Plan,
        };
        Ok(Box::new(Fake(modeltest::Manifest {
            v: 1,
            edition: EDITION.to_owned(),
            panel: modeltest::Panel::Public,
            batch: "fake".to_owned(),
            seed_commit: modeltest::digest(b"fake"),
            problem: "fake".to_owned(),
            cluster: format!("c{seed}"),
            category,
            family,
            level,
            skilled_minutes: [10, 30, 90][usize::from(level) - 1],
            generator: "fake@1".to_owned(),
            checker: "fake@1".to_owned(),
            input_sha256: modeltest::input_hash(&visible())?,
            runtime: None,
            write: vec!["answer".to_owned(), CLAIMS_FILE.to_owned()],
            entry: None,
            limits: modeltest::Limits {
                wall_ms: 1000,
                cpu_ms: 1000,
                memory_mib: 64,
                pids: 1,
                output_bytes: 4096,
            },
            essential: vec!["answer".to_owned()],
            optional: Vec::new(),
        })))
    }

    impl Problem for Fake {
        fn manifest(&self) -> &modeltest::Manifest {
            &self.0
        }

        fn visible_files(&self) -> modeltest::Files {
            visible()
        }

        fn check(&self, session: &mut modeltest::Session<'_>) -> Result<modeltest::Outcomes> {
            let verdict = if session.file("answer") == Some(b"ok".as_slice()) {
                modeltest::Verdict::Pass
            } else {
                modeltest::Verdict::Fail
            };
            Ok(modeltest::Outcomes::from([("answer".to_owned(), verdict)]))
        }
    }

    fn entry(family: usize, level: u8, number: u64) -> Entry {
        let seed = family as u64 * 100 + u64::from(level) * 10 + number;
        Entry {
            id: format!("p{seed}"),
            family: FAMILIES[family],
            level,
            seed,
            cluster: format!("c{seed}"),
            make: fake,
        }
    }

    /// `each` problems of every family and level.
    fn catalog_of(each: u64) -> Vec<Entry> {
        let mut entries = Vec::new();
        for family in 0..FAMILIES.len() {
            for level in 1..=3 {
                entries.extend((0..each).map(|number| entry(family, level, number)));
            }
        }
        entries
    }

    /// The first `count` problems of the smallest catalog, all of one family.
    fn first_of_catalog(count: usize) -> Vec<Entry> {
        catalog_of(1).into_iter().take(count).collect()
    }

    #[derive(Clone, Copy)]
    enum Step {
        Good,
        Wrong,
        Timeout,
        Offline,
        OtherModel,
        NewCli,
        #[cfg(unix)]
        Link,
        Crash,
    }

    /// Plays `steps`, then answers well.
    #[derive(Default)]
    struct Fakes {
        steps: VecDeque<Step>,
        calls: usize,
    }

    impl Sessions for Fakes {
        fn run(&mut self, session: &Session) -> Ran {
            self.calls += 1;
            let files: Vec<_> = fs::read_dir(session.folder).unwrap().collect();
            assert_eq!(files.len(), 1, "the folder is not clean");
            let step = self.steps.pop_front().unwrap_or(Step::Good);
            let answer = session.folder.join("answer");
            let mut ran = Ran {
                end: End::Finished,
                answered_by: Some(session.model.to_owned()),
                cli: "1.0".to_owned(),
                seconds: 2.0,
                tokens: 100,
            };
            let claim = r#"[{"id":"answer","state":"done"}]"#;
            fs::write(session.folder.join(CLAIMS_FILE), claim).unwrap();
            match step {
                Step::Good => fs::write(answer, "ok").unwrap(),
                Step::Wrong => fs::write(answer, "no").unwrap(),
                Step::Timeout => {
                    fs::write(answer, "ok").unwrap();
                    ran.end = End::Agent(AgentFailure::Timeout);
                }
                Step::Offline => ran.end = End::Infrastructure("the network is down".to_owned()),
                Step::OtherModel => {
                    fs::write(answer, "ok").unwrap();
                    ran.answered_by = Some("other".to_owned());
                }
                Step::NewCli => {
                    fs::write(answer, "ok").unwrap();
                    ran.cli = "2.0".to_owned();
                }
                #[cfg(unix)]
                Step::Link => std::os::unix::fs::symlink("task", answer).unwrap(),
                Step::Crash => panic!("roomia was stopped"),
            }
            ran
        }
    }

    /// Lets `room` sessions start.
    struct Allowance {
        room: usize,
    }

    impl Account for Allowance {
        fn outlook(&mut self) -> Outlook {
            Outlook {
                cost: Cost::Points {
                    predicted: 0.5,
                    remaining: 80.0,
                },
                window: Some("5h".to_owned()),
                left: Some((80.0, "5h".to_owned())),
                resets_at: None,
                exhausted: false,
            }
        }

        fn held(&mut self) -> Option<Held> {
            if self.room == 0 {
                return Some(Held {
                    reason: "the cap is reached.".to_owned(),
                    until: Some(Utc::now() + chrono::TimeDelta::hours(1)),
                });
            }
            self.room -= 1;
            None
        }
    }

    struct Bench {
        dir: tempfile::TempDir,
        entries: Vec<Entry>,
        sessions: Fakes,
        account: Allowance,
        said: Vec<String>,
        /// The same, as `--json` prints it.
        events: Vec<serde_json::Value>,
    }

    impl Bench {
        fn new(entries: Vec<Entry>) -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                entries,
                sessions: Fakes::default(),
                account: Allowance { room: usize::MAX },
                said: Vec::new(),
                events: Vec::new(),
            }
        }

        fn store(&self) -> Store {
            Store::at(self.dir.path().join("scores"))
        }

        fn results(&self) -> Vec<Observation> {
            self.store().load(EDITION, &[]).unwrap().observations
        }

        fn run(&mut self, request: &Request) -> Result<()> {
            let store = self.store();
            let said = &mut self.said;
            let events = &mut self.events;
            execute(
                request,
                &store,
                &self.entries,
                &mut self.sessions,
                &mut self.account,
                &mut |event| {
                    said.extend(event.text());
                    events.push(serde_json::to_value(event).unwrap());
                },
            )
        }

        /// The names of the events, in order.
        fn event_names(&self) -> Vec<&str> {
            self.events
                .iter()
                .map(|event| event["event"].as_str().unwrap())
                .collect()
        }

        fn said(&self) -> String {
            self.said.join("\n")
        }
    }

    fn who() -> Who {
        Who {
            service: "claude".to_owned(),
            account: "claude".to_owned(),
            model: "model-a".to_owned(),
            effort: Some("medium".to_owned()),
        }
    }

    /// The whole test with `--yes`.
    fn go() -> Request {
        Request {
            who: who(),
            scope: Scope::default(),
            resume: false,
            yes: true,
        }
    }

    fn quick_documents() -> Request {
        Request {
            scope: Scope {
                quick: true,
                category: Some(Category::Document),
            },
            ..go()
        }
    }

    fn resume() -> Request {
        Request {
            resume: true,
            ..go()
        }
    }

    fn ids<'a>(planned: &[Planned<'a>]) -> BTreeSet<(&'a str, u32)> {
        planned
            .iter()
            .map(|planned| (planned.entry.id.as_str(), planned.repeat))
            .collect()
    }

    #[test]
    fn a_full_plan_is_every_problem_and_seven_repeats_and_holds_the_quick_one() {
        let entries = catalog_of(6);
        let full = plan(&entries, Scope::default());
        assert_eq!(full.len(), entries.len() + 7);
        assert_eq!(ids(&full).len(), full.len());
        let again: Vec<&Planned> = full.iter().filter(|planned| planned.repeat == 1).collect();
        let families: BTreeSet<Family> = again
            .iter()
            .map(|planned| family_of(planned.entry.family))
            .collect();
        let levels: BTreeSet<u8> = again.iter().map(|planned| planned.entry.level).collect();
        assert_eq!((families.len(), levels.len()), (7, 3));

        for category in Category::ALL {
            let scope = Scope {
                quick: true,
                category: Some(category),
            };
            let quick = plan(&entries, scope);
            assert_eq!(quick.len(), 12);
            assert!(ids(&quick).is_subset(&ids(&full)));
            let mut levels = BTreeMap::new();
            let mut families = BTreeMap::new();
            for planned in &quick {
                let family = family_of(planned.entry.family);
                assert_eq!(planned.repeat, 0);
                assert_eq!(family.category(), category);
                *levels.entry(planned.entry.level).or_insert(0) += 1;
                *families.entry(family).or_insert(0) += 1;
            }
            assert_eq!(levels.into_values().collect::<Vec<_>>(), [4, 4, 4]);
            let each = 12 / category.families().len();
            assert_eq!(families.len(), category.families().len());
            assert!(families.into_values().all(|count| count == each));
        }

        let build = Scope {
            quick: false,
            category: Some(Category::Build),
        };
        let build = plan(&entries, build);
        assert_eq!(build.len(), 36 + 2);
        assert!(ids(&build).is_subset(&ids(&full)));
    }

    #[test]
    fn without_yes_the_plan_is_printed_and_nothing_starts() -> Result<()> {
        let mut bench = Bench::new(catalog_of(6));
        let request = Request {
            yes: false,
            ..quick_documents()
        };
        bench.run(&request)?;
        assert_eq!(bench.sessions.calls, 0);
        assert!(!bench.store().dir().exists());
        let said = bench.said();
        assert!(said.contains("12 sessions: 0 done, 12 to run."), "{said}");
        assert!(said.contains("about 6% of the 5h window"), "{said}");
        assert!(said.contains("Nothing was started"), "{said}");
        Ok(())
    }

    #[test]
    fn the_plan_event_holds_the_sessions_the_cost_and_the_folder() -> Result<()> {
        let mut bench = Bench::new(catalog_of(6));
        let request = Request {
            yes: false,
            ..quick_documents()
        };
        bench.run(&request)?;
        assert_eq!(bench.event_names(), ["plan", "not_started"]);
        let plan = &bench.events[0];
        assert_eq!(plan["sessions"], 12);
        assert_eq!(plan["to_run"], 12);
        assert_eq!(plan["quick"], true);
        assert_eq!(plan["category"], "document");
        assert_eq!(plan["cost"]["kind"], "points");
        assert_eq!(plan["cost"]["total"], "6%");
        assert_eq!(plan["cost"]["session"], "0.5%");
        assert_eq!(plan["cost"]["window"], "5h");
        assert_eq!(plan["cost"]["left"], "80%");
        let folder = bench.store().dir().display().to_string();
        assert_eq!(plan["folder"], folder.as_str());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn events_follow_each_session_and_the_pause() -> Result<()> {
        let mut bench = Bench::new(catalog_of(6));
        bench.account.room = 2;
        bench.sessions.steps = VecDeque::from([Step::Good, Step::OtherModel]);
        bench.run(&quick_documents())?;
        assert_eq!(
            bench.event_names(),
            [
                "plan",
                "session_started",
                "session_ended",
                "session_started",
                "session_ended",
                "results",
                "paused",
            ]
        );
        assert_eq!(bench.events[1]["at"], 1);
        assert_eq!(bench.events[1]["of"], 12);
        assert_eq!(bench.events[2]["usable"], true);
        assert_eq!(bench.events[2]["other_model"], serde_json::Value::Null);
        assert_eq!(bench.events[4]["other_model"], "other");
        let reason = bench.events[6]["reason"].as_str().unwrap();
        assert!(reason.contains("the cap is reached"), "{reason}");
        Ok(())
    }

    #[test]
    fn shipped_refuses_an_unisolated_service_and_records_no_result() {
        let mut bench = Bench::new(catalog_of(1));
        let store = bench.store();
        let instance =
            Instance::resolve_at(bench.dir.path(), &route::Settings::default(), "local").unwrap();
        let mut request = go();
        request.who.service = instance.adapter().name().to_owned();
        request.who.account = instance.account_name().to_owned();
        let result = execute(
            &request,
            &store,
            &bench.entries,
            &mut Shipped(&instance),
            &mut bench.account,
            &mut |_| {},
        );
        let error = format!("{:#}", result.unwrap_err());
        let expected = if cfg!(target_os = "linux") {
            "cannot isolate local"
        } else {
            "isolation unavailable"
        };
        assert!(error.contains(expected), "{error}");
        assert!(bench.results().is_empty());
    }

    #[cfg(not(unix))]
    #[test]
    fn without_isolation_it_says_so_before_any_session() {
        let mut bench = Bench::new(catalog_of(1));
        let error = format!("{:#}", bench.run(&go()).unwrap_err());
        assert!(error.contains("isolation unavailable"), "{error}");
        assert_eq!(bench.sessions.calls, 0);
    }

    #[test]
    fn two_runs_of_one_configuration_are_refused() -> Result<()> {
        let mut bench = Bench::new(catalog_of(1));
        let runs = bench.store().dir().join("runs").join(EDITION);
        let _first = lock(&runs, &who().key())?;
        let error = bench.run(&go()).unwrap_err().to_string();
        assert!(error.contains("already running"), "{error}");
        assert_eq!(bench.sessions.calls, 0);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn an_interrupted_run_goes_on_and_pays_for_no_finished_session_twice() -> Result<()> {
        let mut bench = Bench::new(catalog_of(6));
        bench.sessions.steps = VecDeque::from([Step::Good, Step::Good, Step::Crash]);
        let stopped = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            bench.run(&quick_documents())
        }));
        assert!(stopped.is_err());
        assert_eq!(bench.results().len(), 2);

        // `--resume` keeps the quick run of one category.
        bench.run(&resume())?;
        assert_eq!(bench.sessions.calls, 3 + 10);
        let results = bench.results();
        let problems: BTreeSet<&str> = results.iter().map(|run| run.problem.as_str()).collect();
        assert_eq!((results.len(), problems.len()), (12, 12));
        assert!(results.iter().all(|run| run.family == Family::Document));

        bench.run(&resume())?;
        assert_eq!(bench.sessions.calls, 13);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_result_saved_but_not_added_is_added_without_a_new_session() -> Result<()> {
        let mut bench = Bench::new(first_of_catalog(1));
        bench.run(&go())?;
        let lines = bench.store().dir().join(format!("{EDITION}.jsonl"));
        let text = fs::read_to_string(&lines)?;
        let (kept, lost) = text.trim_end().split_once('\n').unwrap();
        fs::write(&lines, format!("{kept}\n"))?;
        let lost: Observation = serde_json::from_str(lost)?;
        let runs = bench.store().dir().join("runs").join(EDITION);
        let bundle = fs::read_dir(&runs)?
            .map(|folder| folder.unwrap().path())
            .find(|folder| {
                fs::read(folder.join("evidence.json"))
                    .is_ok_and(|text| Some(modeltest::digest(&text)) == lost.evidence_sha256)
            })
            .unwrap();
        fs::write(bundle.join(PENDING), serde_json::to_vec(&lost)?)?;

        bench.run(&resume())?;
        assert_eq!(bench.sessions.calls, 2);
        assert_eq!(bench.results().len(), 2);
        assert!(!bundle.join(PENDING).exists());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn an_infrastructure_failure_is_logged_and_the_session_stays_to_be_done() -> Result<()> {
        let mut bench = Bench::new(catalog_of(6));
        bench.sessions.steps = VecDeque::from([Step::Good, Step::Offline]);
        let error = bench.run(&quick_documents()).unwrap_err().to_string();
        assert!(error.contains("the network is down"), "{error}");
        assert_eq!(bench.results().len(), 1);
        let runs = bench.store().dir().join("runs").join(EDITION);
        let log = fs::read_to_string(log_path(&runs))?;
        assert!(log.contains("the network is down"), "{log}");

        bench.run(&resume())?;
        assert_eq!(bench.sessions.calls, 2 + 11);
        assert_eq!(bench.results().len(), 12);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_failure_of_the_agent_counts() -> Result<()> {
        let mut bench = Bench::new(first_of_catalog(2));
        bench.sessions.steps = VecDeque::from([Step::Timeout, Step::Link, Step::Wrong]);
        bench.run(&go())?;
        let results = bench.results();
        let ends: Vec<(Status, Option<bool>)> =
            results.iter().map(|run| (run.status, run.usable)).collect();
        assert_eq!(
            ends,
            [
                (Status::AgentTimeout, Some(false)),
                (Status::InvalidSubmission, Some(false)),
                (Status::Finished, Some(false)),
            ]
        );
        assert_eq!(results[2].false_done, 1);
        let calls = bench.sessions.calls;
        bench.run(&resume())?;
        assert_eq!(bench.sessions.calls, calls);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn an_answer_from_another_model_is_recorded_as_such() -> Result<()> {
        let mut bench = Bench::new(first_of_catalog(1));
        bench.sessions.steps = VecDeque::from([Step::OtherModel]);
        bench.run(&go())?;
        let results = bench.results();
        assert_eq!(results[0].answered_by.as_deref(), Some("other"));
        let note = scores::note(
            &results,
            EDITION,
            &results[0].config,
            Category::Build,
            None,
            None,
        );
        assert_eq!((note.n, note.left_out.other_model), (0, 1));
        assert!(bench.said().contains("answered by other"));
        bench.run(&resume())?;
        assert_eq!(bench.sessions.calls, 2);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn the_cap_stops_the_run_and_it_goes_on_later() -> Result<()> {
        let mut bench = Bench::new(catalog_of(6));
        bench.account.room = 2;
        bench.run(&quick_documents())?;
        assert_eq!(bench.sessions.calls, 2);
        let said = bench.said();
        assert!(said.contains("the cap is reached"), "{said}");
        assert!(said.contains("can go on after"), "{said}");
        assert!(said.contains("on this computer only"), "{said}");

        bench.account.room = usize::MAX;
        bench.run(&resume())?;
        assert_eq!(bench.sessions.calls, 12);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_new_cli_version_stops_the_run() -> Result<()> {
        let mut bench = Bench::new(catalog_of(6));
        bench.sessions.steps = VecDeque::from([Step::Good, Step::NewCli]);
        bench.run(&quick_documents())?;
        assert_eq!(bench.sessions.calls, 2);
        assert!(bench.said().contains("changed from 1.0 to 2.0"));
        Ok(())
    }

    #[test]
    fn a_window_with_nothing_left_holds_the_run_until_it_resets() {
        let now = Utc::now();
        let reset = now + chrono::TimeDelta::hours(2);
        let quota = |used| Quota {
            agent: "claude".to_owned(),
            windows: vec![Window {
                name: "5 h".to_owned(),
                used,
                resets_at: Some(reset),
                read_at: Some(now),
                credits: None,
            }],
            limits: Default::default(),
            plan: None,
            error: None,
        };
        let forecast = QuotaForecast::default();
        assert!(held(&quota(Reading::Exact(10.0)), forecast, now).is_none());
        for used in [Reading::Exact(100.0), Reading::Limited] {
            let held = held(&quota(used), forecast, now).unwrap();
            assert_eq!(held.until, Some(reset));
        }
    }
}
