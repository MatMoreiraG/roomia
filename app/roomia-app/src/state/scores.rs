//! The model test screen's state, with no GPUI types: what is picked, the plan, the run that is
//! going and the notes. The test itself is `roomia scores test`, and the notes are those of
//! `roomia scores`; this module only runs the two commands and reads their JSON.
//!
//! A test spends quota, so nothing runs before its plan was shown and confirmed, and none
//! outlives the app: the CLI stops when the standard input held by [`Runner`] closes.

use std::{
    collections::BTreeMap,
    io::{self, BufRead, BufReader, Read},
    path::{Path, PathBuf},
    process::{ChildStdin, Command, ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, Receiver},
    },
    thread,
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use roomia_core::{
    adapter::{Effort, capture},
    scores::{Category, Family, Source},
};
use roomia_platform::process::{self, GroupChild, Stop};
use serde::Deserialize;

use super::settings_models::AccountCatalog;

/// Longest a plan may take: every problem left to run is built for it.
const PLAN_TIMEOUT: Duration = Duration::from_secs(120);
/// Longest reading the notes may take.
const NOTES_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a stopped test may take to end by itself, for a result that is being saved.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// How often a running test is checked for its end.
const CHECK_EVERY: Duration = Duration::from_millis(100);

mod text {
    use roomia_i18n::t;

    pub fn no_binary(error: &str) -> String {
        t("model_test.no_binary", "No roomia binary: {error}").replace("{error}", error)
    }

    pub fn no_problems() -> &'static str {
        t(
            "model_test.no_problems",
            "This version of roomia has no test problems yet, so there is nothing to run.",
        )
    }

    pub fn unreadable(what: &str) -> String {
        t(
            "model_test.unreadable",
            "The answer of the roomia command cannot be read: {error}",
        )
        .replace("{error}", what)
    }
}

/// The effort picked: the CLI's own, or a named one. Not picking is neither.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EffortPick {
    CliDefault,
    Named(String),
}

/// How much of the test to run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Size {
    Whole,
    OneCategory,
    /// 12 problems of one category.
    Quick,
    /// Go on with the last run of this configuration, whatever its size was.
    Resume,
}

impl Size {
    pub const ALL: [Self; 4] = [Self::Whole, Self::OneCategory, Self::Quick, Self::Resume];

    pub fn needs_category(self) -> bool {
        matches!(self, Self::OneCategory | Self::Quick)
    }
}

/// What the person has picked so far. Nothing is picked for them.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Picks {
    pub agent: Option<String>,
    pub model: Option<String>,
    pub effort: Option<EffortPick>,
    pub size: Option<Size>,
    pub category: Option<Category>,
}

/// One change of the picks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pick {
    Agent(String),
    Model(String),
    Effort(EffortPick),
    Size(Size),
    Category(Category),
}

impl Picks {
    /// The test asked for, once everything it needs is picked.
    pub fn request(&self) -> Option<Request> {
        let size = self.size?;
        let category = if size.needs_category() {
            Some(self.category?)
        } else {
            None
        };
        Some(Request {
            agent: self.agent.clone()?,
            model: self.model.clone()?,
            effort: match self.effort.clone()? {
                EffortPick::CliDefault => None,
                EffortPick::Named(effort) => Some(effort),
            },
            size,
            category,
        })
    }
}

/// A complete `roomia scores test`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    agent: String,
    model: String,
    effort: Option<String>,
    size: Size,
    category: Option<Category>,
}

impl Request {
    /// The arguments of the plan, or of the run itself.
    fn args(&self, run: bool) -> Vec<&str> {
        let mut args = vec!["scores", "test", "--json"];
        args.extend(["--agent", self.agent.as_str()]);
        args.extend(["--model", self.model.as_str()]);
        if let Some(effort) = &self.effort {
            args.extend(["--effort", effort.as_str()]);
        }
        if let Some(category) = self.category {
            args.extend(["--category", category.name()]);
        }
        match self.size {
            Size::Whole | Size::OneCategory => {}
            Size::Quick => args.push("--quick"),
            Size::Resume => args.push("--resume"),
        }
        if run {
            args.extend(["--yes", "--stop-with-stdin"]);
        }
        args
    }
}

/// The efforts of `catalog` that a test can be asked for.
pub fn efforts(catalog: &AccountCatalog) -> impl Iterator<Item = &String> {
    catalog
        .efforts
        .iter()
        .filter(|effort| effort.parse::<Effort>().is_ok())
}

/// A line of `roomia scores test --json`. Fields and events the screen does not use are left out.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    Empty,
    Plan(Plan),
    NotStarted {
        problem: Option<String>,
    },
    SessionStarted {
        of: usize,
        name: String,
    },
    SessionEnded(Session),
    AllRun,
    Paused {
        reason: String,
    },
    #[serde(other)]
    Other,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Plan {
    pub edition: String,
    pub service: String,
    pub model: String,
    pub effort: Option<String>,
    pub quick: bool,
    pub category: Option<Category>,
    pub sessions: usize,
    pub done: Vec<String>,
    pub to_run: usize,
    pub cost: Option<Price>,
    pub folder: String,
}

/// The predicted use of the account's quota, already in figures such as `6%`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Price {
    pub kind: PriceKind,
    pub total: Option<String>,
    pub session: Option<String>,
    pub window: Option<String>,
    pub left: Option<String>,
    pub left_window: Option<String>,
    pub resets: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PriceKind {
    Free,
    Points,
    Unknown,
}

/// A session with a saved result.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Session {
    pub name: String,
    pub usable: bool,
    /// The model that answered instead of the one asked.
    pub other_model: Option<String>,
    pub seconds: f64,
    pub tokens: u64,
}

/// A plan as shown, with what it was made for: a confirmation runs exactly that.
#[derive(Clone, Debug, PartialEq)]
pub struct Planned {
    request: Request,
    pub plan: Plan,
    /// Why this computer cannot run the sessions.
    pub problem: Option<String>,
}

impl Planned {
    pub fn can_start(&self) -> bool {
        self.plan.to_run > 0 && self.problem.is_none()
    }
}

/// A run, going or ended.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Run {
    /// The sessions this run has to do.
    pub total: usize,
    pub sessions: Vec<Session>,
    /// The session that is going.
    pub current: Option<String>,
    pub stopping: bool,
    all_run: bool,
    paused: Option<String>,
}

impl Run {
    fn on_event(&mut self, event: Event) {
        match event {
            Event::SessionStarted { of, name } => {
                self.total = of;
                self.current = Some(name);
            }
            Event::SessionEnded(session) => {
                self.current = None;
                self.sessions.push(session);
            }
            Event::AllRun => self.all_run = true,
            Event::Paused { reason } => self.paused = Some(reason),
            Event::Empty | Event::Plan(_) | Event::NotStarted { .. } | Event::Other => {}
        }
    }

    fn end(&self, result: Result<(), String>) -> End {
        if let Some(reason) = &self.paused {
            return End::Paused(reason.clone());
        }
        match result {
            _ if self.all_run => End::Complete,
            _ if self.stopping => End::Stopped,
            Ok(()) => End::Complete,
            Err(error) => End::Failed(error),
        }
    }
}

/// How a run ended. All but `Complete` can go on with [`Size::Resume`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum End {
    Complete,
    /// The CLI stopped by itself, such as at a quota cap, and says when it can go on.
    Paused(String),
    /// The person stopped it.
    Stopped,
    Failed(String),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub enum Phase {
    #[default]
    Picking,
    /// The plan is being made; nothing is spent.
    Planning,
    PlanFailed(String),
    Planned(Planned),
    Running(Run),
    Ended(Run, End),
}

/// The test side of the screen.
#[derive(Debug, Default)]
pub struct Test {
    picks: Picks,
    phase: Phase,
    /// Counts plans asked for, so that a late answer is not taken for the current picks.
    asked: u64,
}

impl Test {
    pub fn picks(&self) -> &Picks {
        &self.picks
    }

    pub fn phase(&self) -> &Phase {
        &self.phase
    }

    pub fn is_running(&self) -> bool {
        matches!(self.phase, Phase::Running(_))
    }

    /// Changes one pick. A plan is only good for the picks it was made for, so it goes away. A
    /// running test keeps its picks.
    pub fn pick(&mut self, pick: Pick) {
        if self.is_running() {
            return;
        }
        match pick {
            Pick::Agent(agent) => {
                if self.picks.agent.as_ref() != Some(&agent) {
                    // Another account has other models and efforts.
                    self.picks.model = None;
                    self.picks.effort = None;
                }
                self.picks.agent = Some(agent);
            }
            Pick::Model(model) => self.picks.model = Some(model),
            Pick::Effort(effort) => self.picks.effort = Some(effort),
            Pick::Size(size) => self.picks.size = Some(size),
            Pick::Category(category) => self.picks.category = Some(category),
        }
        self.forget_plan();
    }

    /// Drops the plan and any plan on its way, but never a running test.
    pub fn forget_plan(&mut self) {
        if !self.is_running() {
            self.asked += 1;
            self.phase = Phase::Picking;
        }
    }

    /// Asks for the plan of the picks: what to plan, and the number to answer with.
    pub fn start_plan(&mut self) -> Option<(u64, Request)> {
        if matches!(self.phase, Phase::Planning | Phase::Running(_)) {
            return None;
        }
        let request = self.picks.request()?;
        self.asked += 1;
        self.phase = Phase::Planning;
        Some((self.asked, request))
    }

    pub fn finish_plan(&mut self, asked: u64, plan: Result<Planned, String>) {
        if asked == self.asked && self.phase == Phase::Planning {
            self.phase = match plan {
                Ok(planned) => Phase::Planned(planned),
                Err(error) => Phase::PlanFailed(error),
            };
        }
    }

    /// The person confirmed the plan on screen: what to run. `None` without such a plan.
    pub fn confirm(&mut self) -> Option<Request> {
        let Phase::Planned(planned) = &self.phase else {
            return None;
        };
        if !planned.can_start() {
            return None;
        }
        let request = planned.request.clone();
        self.phase = Phase::Running(Run {
            total: planned.plan.to_run,
            ..Run::default()
        });
        Some(request)
    }

    pub fn stopping(&mut self) {
        if let Phase::Running(run) = &mut self.phase {
            run.stopping = true;
        }
    }

    /// Whether closing now would cut off a test that nobody asked to stop.
    pub fn holds_close(&self) -> bool {
        matches!(&self.phase, Phase::Running(run) if !run.stopping)
    }

    pub fn on_message(&mut self, message: Message) {
        let Phase::Running(run) = &mut self.phase else {
            return;
        };
        match message {
            Message::Event(event) => run.on_event(event),
            Message::Ended(result) => {
                let mut run = std::mem::take(run);
                run.current = None;
                let end = run.end(result);
                self.phase = Phase::Ended(run, end);
            }
        }
    }
}

fn command(binary: &Path, room: Option<&Path>, args: &[&str]) -> Command {
    let mut command = Command::new(binary);
    if let Some(room) = room {
        command.arg("--room").arg(room);
    }
    command.args(args);
    command
}

/// Where the roomia binary is, from a path the app was given.
fn program(binary: Result<PathBuf, String>) -> Result<PathBuf, String> {
    let binary = binary.map_err(|error| text::no_binary(&error))?;
    std::path::absolute(binary).map_err(|error| error.to_string())
}

/// Runs a command that spends nothing and returns what it prints. Blocks.
fn read(
    binary: Result<PathBuf, String>,
    room: Option<&Path>,
    args: &[&str],
    timeout: Duration,
) -> Result<String, String> {
    let output = capture(command(&program(binary)?, room, args), timeout)
        .map_err(|error| format!("{error:#}"))?;
    output
        .ensure_success("roomia")
        .map_err(|error| error.to_string())?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Makes the plan of `request`. No session runs. Blocks.
pub fn plan(
    binary: Result<PathBuf, String>,
    room: Option<&Path>,
    request: Request,
) -> Result<Planned, String> {
    let output = read(binary, room, &request.args(false), PLAN_TIMEOUT)?;
    parse_plan(&output, request)
}

fn parse_plan(output: &str, request: Request) -> Result<Planned, String> {
    let mut plan = None;
    let mut problem = None;
    for line in output.lines() {
        match serde_json::from_str(line) {
            Ok(Event::Empty) => return Err(text::no_problems().to_owned()),
            Ok(Event::Plan(read)) => plan = Some(read),
            Ok(Event::NotStarted { problem: read }) => problem = read,
            Ok(_) => {}
            Err(error) => return Err(text::unreadable(&error.to_string())),
        }
    }
    Ok(Planned {
        request,
        plan: plan.ok_or_else(|| text::unreadable("no plan"))?,
        problem,
    })
}

/// What a running test reports.
#[derive(Debug, PartialEq)]
pub enum Message {
    Event(Event),
    /// The CLI has exited. Always the last message.
    Ended(Result<(), String>),
}

/// A running test. Stopping or dropping it, and the end of the app in any way, closes the CLI's
/// standard input, and the CLI then ends at once with the session it runs.
pub struct Runner {
    input: Option<ChildStdin>,
    stop: Arc<AtomicBool>,
    messages: Receiver<Message>,
}

impl Runner {
    /// Starts the test of a confirmed plan.
    pub fn start(
        binary: Result<PathBuf, String>,
        room: Option<&Path>,
        request: &Request,
    ) -> Result<Self, String> {
        Self::spawn(command(&program(binary)?, room, &request.args(true)))
            .map_err(|error| error.to_string())
    }

    fn spawn(mut command: Command) -> io::Result<Self> {
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = process::spawn_group(&mut command)?;
        let input = child.child().stdin.take();
        let stop = Arc::new(AtomicBool::new(false));
        let (sender, messages) = mpsc::channel();
        let stopped = stop.clone();
        // An error here drops `input`, which stops the child.
        thread::Builder::new()
            .name("model-test".into())
            .spawn(move || {
                let stdout = child.child().stdout.take();
                let stderr = child.child().stderr.take();
                let events = sender.clone();
                let reader = thread::spawn(move || {
                    let Some(stdout) = stdout else { return };
                    for line in BufReader::new(stdout).lines() {
                        let Ok(line) = line else { break };
                        if let Ok(event) = serde_json::from_str(&line) {
                            let _ = events.send(Message::Event(event));
                        }
                    }
                });
                let errors = thread::spawn(move || {
                    let mut bytes = Vec::new();
                    if let Some(mut stderr) = stderr {
                        let _ = stderr.read_to_end(&mut bytes);
                    }
                    String::from_utf8_lossy(&bytes).trim().to_owned()
                });
                let status = wait(&mut child, &stopped);
                let _ = reader.join();
                let errors = errors.join().unwrap_or_default();
                let result = match status {
                    Ok(status) if status.success() => Ok(()),
                    Ok(status) if errors.is_empty() => Err(status.to_string()),
                    Ok(_) => Err(errors),
                    Err(error) => Err(error.to_string()),
                };
                let _ = sender.send(Message::Ended(result));
            })?;
        Ok(Self {
            input,
            stop,
            messages,
        })
    }

    /// Asks the test to end. Its last message comes once it has.
    pub fn stop(&mut self) {
        self.input = None;
        self.stop.store(true, Ordering::Relaxed);
    }

    /// The messages since the last call.
    pub fn messages(&self) -> Vec<Message> {
        self.messages.try_iter().collect()
    }
}

impl Drop for Runner {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Waits for the child to exit, and kills it when it is still there [`STOP_GRACE`] after a stop.
fn wait(child: &mut GroupChild, stop: &AtomicBool) -> io::Result<ExitStatus> {
    let mut deadline = None;
    loop {
        if let Some(status) = child.child().try_wait()? {
            return Ok(status);
        }
        if stop.load(Ordering::Relaxed) {
            let at = *deadline.get_or_insert_with(|| Instant::now() + STOP_GRACE);
            if Instant::now() >= at {
                let _ = child.stop(Stop::Kill);
            }
        }
        thread::sleep(CHECK_EVERY);
    }
}

/// The filters of `roomia scores`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filter {
    pub category: Option<Category>,
    pub level: Option<u8>,
    /// Part of a model's name; empty for every model.
    pub model: String,
    /// Empty for the newest edition.
    pub edition: String,
    pub details: bool,
}

impl Filter {
    fn args(&self) -> Vec<String> {
        let mut args = vec!["scores".to_owned(), "--json".to_owned()];
        let mut add = |name: &str, value: &str| {
            args.extend([name.to_owned(), value.to_owned()]);
        };
        if let Some(category) = self.category {
            add("--category", category.name());
        }
        if let Some(level) = self.level {
            add("--level", &level.to_string());
        }
        for (name, value) in [("--model", &self.model), ("--edition", &self.edition)] {
            if !value.trim().is_empty() {
                add(name, value.trim());
            }
        }
        if self.details {
            args.push("--details".to_owned());
        }
        args
    }
}

/// `roomia scores --json`.
#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Report {
    pub edition: Option<String>,
    /// Where the result files are kept.
    pub folder: String,
    pub configurations: Vec<Row>,
    pub bad_lines: Vec<BadLine>,
}

impl Report {
    /// Whether some note adds together the runs of more than one source.
    pub fn mixes_sources(&self) -> bool {
        self.configurations.iter().any(|row| row.sources.len() > 1)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Row {
    pub service: String,
    pub model: String,
    pub effort: Option<String>,
    pub cli: String,
    pub notes: BTreeMap<Category, Note>,
    pub sources: Vec<Source>,
    /// With `--details` only, as `other_cli`.
    #[serde(default)]
    pub by_source: Vec<FromSource>,
    /// Runs per other CLI version, which are in no note.
    #[serde(default)]
    pub other_cli: BTreeMap<String, u32>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Note {
    /// The CLI's own words; they end in `?` when there were few tests.
    text: String,
    pub n: u32,
    pub percent: Option<f64>,
}

impl Note {
    pub fn few(&self) -> bool {
        self.text.ends_with('?')
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct FromSource {
    pub source: Source,
    pub runs: u32,
    pub left_out: u32,
    pub first: DateTime<Utc>,
    pub last: DateTime<Utc>,
    pub results: Vec<Cell>,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct Cell {
    pub level: u8,
    pub family: Family,
    pub usable: u32,
    pub total: u32,
    pub interval: Option<Interval>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
pub struct Interval {
    pub low: f64,
    pub high: f64,
}

#[derive(Clone, Debug, Deserialize, PartialEq)]
pub struct BadLine {
    pub file: String,
    pub line: usize,
    pub reason: String,
}

/// Reads the notes `filter` asks for. It spends nothing. Blocks.
pub fn notes(
    binary: Result<PathBuf, String>,
    room: Option<&Path>,
    filter: &Filter,
) -> Result<Report, String> {
    let args = filter.args();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let output = read(binary, room, &args, NOTES_TIMEOUT)?;
    serde_json::from_str(&output).map_err(|error| text::unreadable(&error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAN: &str = r#"{"event":"plan","edition":"2026.1","service":"claude","model":"opus","effort":null,"quick":true,"category":"document","sessions":12,"done":["p1","p2"],"to_run":10,"cost":{"kind":"points","total":"5%","session":"0.5%","window":"5h","left":"80%","left_window":"5h","resets":"14:00"},"folder":"/config/scores"}"#;

    fn picked() -> Test {
        let mut test = Test::default();
        for pick in [
            Pick::Agent("claude".into()),
            Pick::Model("opus".into()),
            Pick::Effort(EffortPick::CliDefault),
            Pick::Size(Size::Quick),
            Pick::Category(Category::Document),
        ] {
            test.pick(pick);
        }
        test
    }

    fn planned(request: Request) -> Planned {
        let output = format!("{PLAN}\n{{\"event\":\"not_started\",\"problem\":null}}\n");
        parse_plan(&output, request).unwrap()
    }

    fn running() -> Test {
        let mut test = picked();
        let (asked, request) = test.start_plan().unwrap();
        test.finish_plan(asked, Ok(planned(request)));
        assert!(test.confirm().is_some());
        test
    }

    fn event(line: &str) -> Message {
        Message::Event(serde_json::from_str(line).unwrap())
    }

    fn end_of(test: &Test) -> &End {
        match test.phase() {
            Phase::Ended(_, end) => end,
            other => panic!("not ended: {other:?}"),
        }
    }

    #[test]
    fn nothing_is_picked_at_first_and_every_pick_is_needed() {
        let mut test = Test::default();
        assert_eq!(test.picks(), &Picks::default());
        assert!(test.start_plan().is_none());
        let picks = [
            Pick::Agent("claude".into()),
            Pick::Model("opus".into()),
            Pick::Effort(EffortPick::Named("high".into())),
            Pick::Size(Size::Quick),
        ];
        for pick in picks {
            test.pick(pick);
            assert!(test.start_plan().is_none());
        }
        test.pick(Pick::Category(Category::Plan));
        assert!(test.start_plan().is_some());
        // A second click while the plan is made asks for nothing.
        assert!(test.start_plan().is_none());
    }

    #[test]
    fn another_agent_clears_the_model_and_the_effort() {
        let mut test = picked();
        test.pick(Pick::Agent("claude".into()));
        assert_eq!(test.picks().model.as_deref(), Some("opus"));
        test.pick(Pick::Agent("codex".into()));
        assert_eq!(test.picks().model, None);
        assert_eq!(test.picks().effort, None);
        assert_eq!(test.picks().size, Some(Size::Quick));
    }

    #[test]
    fn only_a_run_has_yes_and_it_ends_with_the_app() {
        let mut picks = picked().picks().clone();
        let request = picks.request().unwrap();
        let plan = [
            "scores",
            "test",
            "--json",
            "--agent",
            "claude",
            "--model",
            "opus",
            "--category",
            "document",
            "--quick",
        ];
        assert_eq!(request.args(false), plan);
        let run = request.args(true);
        assert_eq!(run[..plan.len()], plan);
        assert_eq!(run[plan.len()..], ["--yes", "--stop-with-stdin"]);

        // The CLI refuses a category with `--resume`, and the last run has its own.
        picks.size = Some(Size::Resume);
        picks.effort = Some(EffortPick::Named("high".into()));
        let args = picks.request().unwrap();
        let args = args.args(false);
        assert_eq!(args[7..], ["--effort", "high", "--resume"]);

        picks.size = Some(Size::Whole);
        assert_eq!(picks.request().unwrap().category, None);
    }

    #[test]
    fn the_room_goes_first_as_one_argument() {
        let room = Path::new("/work/room $(foo)");
        let command = command(Path::new("/opt/roomia"), Some(room), &["scores"]);
        let args: Vec<_> = command.get_args().collect();
        assert_eq!(args, ["--room", "/work/room $(foo)", "scores"]);
    }

    #[test]
    fn a_plan_is_read_with_its_cost_and_folder() {
        let planned = planned(picked().picks().request().unwrap());
        assert!(planned.can_start());
        assert_eq!((planned.plan.sessions, planned.plan.to_run), (12, 10));
        assert_eq!(planned.plan.folder, "/config/scores");
        let cost = planned.plan.cost.unwrap();
        assert_eq!(cost.kind, PriceKind::Points);
        assert_eq!(cost.total.as_deref(), Some("5%"));
    }

    #[test]
    fn a_plan_this_computer_cannot_run_or_with_nothing_left_does_not_start() {
        let mut test = picked();
        let (asked, request) = test.start_plan().unwrap();
        let mut plan = planned(request);
        plan.problem = Some("no python".into());
        test.finish_plan(asked, Ok(plan.clone()));
        assert!(test.confirm().is_none());

        let (asked, _) = test.start_plan().unwrap();
        plan.problem = None;
        plan.plan.to_run = 0;
        test.finish_plan(asked, Ok(plan));
        assert!(test.confirm().is_none());
        assert!(!test.is_running());
    }

    #[test]
    fn an_empty_or_unreadable_answer_is_an_error() {
        let request = picked().picks().request().unwrap();
        let empty = r#"{"event":"empty","edition":"2026.1"}"#;
        let error = parse_plan(empty, request.clone()).unwrap_err();
        assert!(error.contains("no test problems"), "{error}");
        assert!(parse_plan("Test of claude", request.clone()).is_err());
        assert!(parse_plan("", request).is_err());
    }

    #[test]
    fn a_change_drops_the_plan_and_a_late_answer() {
        let mut test = picked();
        let (asked, request) = test.start_plan().unwrap();
        test.pick(Pick::Model("sonnet".into()));
        test.finish_plan(asked, Ok(planned(request)));
        assert_eq!(test.phase(), &Phase::Picking);
        assert!(test.confirm().is_none());

        let (asked, request) = test.start_plan().unwrap();
        test.finish_plan(asked, Ok(planned(request)));
        test.pick(Pick::Size(Size::Whole));
        assert!(test.confirm().is_none());
    }

    #[test]
    fn a_run_shows_its_sessions_and_keeps_its_picks() {
        let mut test = running();
        test.on_message(event(
            r#"{"event":"session_started","at":1,"of":10,"name":"p3"}"#,
        ));
        let Phase::Running(run) = test.phase() else {
            panic!("not running");
        };
        assert_eq!((run.total, run.current.as_deref()), (10, Some("p3")));
        test.on_message(event(
            r#"{"event":"session_ended","at":1,"of":10,"name":"p3","usable":true,"other_model":null,"model":"opus","seconds":2.5,"tokens":100}"#,
        ));
        let Phase::Running(run) = test.phase() else {
            panic!("not running");
        };
        assert_eq!((run.sessions.len(), run.current.as_deref()), (1, None));
        assert!(run.sessions[0].usable);

        test.pick(Pick::Agent("codex".into()));
        test.forget_plan();
        assert!(test.is_running());
        assert_eq!(test.picks().agent.as_deref(), Some("claude"));
        assert!(test.start_plan().is_none());
    }

    #[test]
    fn each_end_is_told_apart() {
        let failed = || Message::Ended(Err("the network is down".into()));

        let mut test = running();
        test.on_message(event(r#"{"event":"all_run","sessions":10,"tokens":9}"#));
        test.on_message(event(r#"{"event":"results","notes":"table"}"#));
        test.on_message(Message::Ended(Ok(())));
        assert_eq!(end_of(&test), &End::Complete);

        let mut test = running();
        test.on_message(event(r#"{"event":"paused","reason":"the cap"}"#));
        test.on_message(Message::Ended(Ok(())));
        assert_eq!(end_of(&test), &End::Paused("the cap".into()));

        let mut test = running();
        test.on_message(failed());
        assert_eq!(end_of(&test), &End::Failed("the network is down".into()));

        let mut test = running();
        assert!(test.holds_close());
        test.stopping();
        assert!(!test.holds_close());
        test.on_message(failed());
        assert_eq!(end_of(&test), &End::Stopped);

        // Going on shows a new plan first.
        test.pick(Pick::Size(Size::Resume));
        assert!(test.confirm().is_none());
        let (_, request) = test.start_plan().unwrap();
        assert!(request.args(false).contains(&"--resume"));
        assert!(!request.args(false).contains(&"--yes"));
    }

    #[test]
    fn the_filters_are_those_of_the_cli() {
        assert_eq!(Filter::default().args(), ["scores", "--json"]);
        let filter = Filter {
            category: Some(Category::Build),
            level: Some(2),
            model: " opus ".into(),
            edition: "2026.1".into(),
            details: true,
        };
        assert_eq!(
            filter.args(),
            [
                "scores",
                "--json",
                "--category",
                "build",
                "--level",
                "2",
                "--model",
                "opus",
                "--edition",
                "2026.1",
                "--details",
            ]
        );
    }

    #[test]
    fn the_notes_are_read_with_and_without_details() {
        let report: Report = serde_json::from_str(
            r#"{"edition":"2026.1","folder":"/config/scores","level":null,"configurations":[
                {"service":"claude","model":"opus","effort":"high","cli":"2.1.0",
                 "notes":{"build":{"text":"78% of 9 ?","n":9,"usable":7,"percent":77.7},
                          "plan":{"text":"not tested","n":0,"usable":0,"percent":null}},
                 "sources":["local","imported"],
                 "by_source":[{"source":"local","runs":9,"left_out":1,
                    "first":"2026-12-20T10:00:00Z","last":"2026-12-21T10:00:00Z",
                    "results":[{"level":2,"family":"code","usable":7,"total":9,
                                "interval":{"low":40.0,"high":93.0}}]}],
                 "other_cli":{"1.0.0":1}},
                {"service":"codex","model":"gpt","effort":null,"cli":"1","notes":{},"sources":[]}
               ],"bad_lines":[{"file":"/config/scores/2026.1.jsonl","line":2,"reason":"broken"}]}"#,
        )
        .unwrap();
        assert!(report.mixes_sources());
        let row = &report.configurations[0];
        assert!(row.notes[&Category::Build].few());
        assert_eq!(row.notes[&Category::Plan].percent, None);
        assert_eq!(row.by_source[0].results[0].level, 2);
        assert_eq!(row.other_cli["1.0.0"], 1);
        assert!(report.configurations[1].by_source.is_empty());
        assert_eq!(report.bad_lines[0].line, 2);
    }

    #[cfg(unix)]
    fn shell(script: &str) -> Runner {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        Runner::spawn(command).unwrap()
    }

    #[cfg(unix)]
    fn messages_to_the_end(runner: &Runner) -> Vec<Message> {
        let mut messages = Vec::new();
        while !matches!(messages.last(), Some(Message::Ended(_))) {
            let limit = Duration::from_secs(20);
            messages.push(runner.messages.recv_timeout(limit).unwrap());
        }
        messages
    }

    #[cfg(unix)]
    #[test]
    fn a_runner_passes_the_events_and_the_error_on() {
        let runner = shell(
            r#"echo '{"event":"all_run","sessions":1,"tokens":2}'; echo noise; echo bad >&2; exit 1"#,
        );
        assert_eq!(
            messages_to_the_end(&runner),
            [
                Message::Event(Event::AllRun),
                Message::Ended(Err("bad".into())),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_stop_closes_the_input_of_the_test() {
        // Like the CLI, it goes on until its standard input closes.
        let mut runner = shell("cat >/dev/null; exit 130");
        assert!(runner.messages().is_empty());
        runner.stop();
        assert!(matches!(
            messages_to_the_end(&runner)[..],
            [Message::Ended(Err(_))]
        ));
    }

    #[cfg(unix)]
    #[test]
    fn a_dropped_runner_leaves_no_test_running() {
        let dir = tempfile::tempdir().unwrap();
        let ended = dir.path().join("ended");
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", "cat >/dev/null; : >\"$1\"", "sh"])
            .arg(&ended);
        drop(Runner::spawn(command).unwrap());
        let start = Instant::now();
        while !ended.exists() {
            assert!(start.elapsed() < Duration::from_secs(20), "still running");
            thread::sleep(Duration::from_millis(20));
        }
    }
}
