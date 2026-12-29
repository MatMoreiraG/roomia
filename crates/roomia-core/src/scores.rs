//! Test results of model configurations, the notes computed from them, and the recommendation
//! for one kind of task.
//!
//! The observations are the truth: [`note`] and [`recommend`] are pure functions over them, and
//! [`Store`] only keeps them. A number here never says that one model is better than another.
//! That needs a paired comparison on the same problems, which does not exist yet.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use roomia_platform::fs::FileLock as _;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{room::atomic_write, state::UnlockOnDrop};

/// The version of the observation format this code reads and writes.
pub const VERSION: u32 = 1;

/// What a failed delivery costs the leader to recover, as a share of the quota left. This is a
/// starting assumption, not a measurement: real jobs will calibrate it.
pub const DEFAULT_FAILURE_COST: f64 = 0.03;

/// Observations after which a level stands on its own and borrows nothing from its neighbours.
const FULL_LEVEL: f64 = 9.0;

/// A note from fewer runs than this gets a `?`.
pub const FEW: u32 = 30;

/// The normal quantile of a 95% interval.
const Z: f64 = 1.959_964;

const RESAMPLES: usize = 2000;
/// Fixed, so that the same observations always give the same interval.
const SEED: u64 = 296;

/// The kind of task, as shown in the menu.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    Build,
    Analyze,
    Document,
    Plan,
}

impl Category {
    pub const ALL: [Self; 4] = [Self::Build, Self::Analyze, Self::Document, Self::Plan];

    pub fn name(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Analyze => "analyze",
            Self::Document => "document",
            Self::Plan => "plan",
        }
    }

    pub fn families(self) -> &'static [Family] {
        match self {
            Self::Build => &[Family::Code, Family::Operate],
            Self::Analyze => &[Family::Data, Family::Read, Family::Review],
            Self::Document => &[Family::Document],
            Self::Plan => &[Family::Plan],
        }
    }
}

/// A finer kind of task inside a [`Category`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Family {
    Code,
    Operate,
    Data,
    Read,
    Review,
    Document,
    Plan,
}

impl Family {
    const COUNT: usize = 7;

    pub fn category(self) -> Category {
        match self {
            Self::Code | Self::Operate => Category::Build,
            Self::Data | Self::Read | Self::Review => Category::Analyze,
            Self::Document => Category::Document,
            Self::Plan => Category::Plan,
        }
    }
}

/// How long a skilled person would need: up to 15 minutes, up to an hour, up to four hours.
/// Stored as 1, 2 or 3.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
#[serde(try_from = "u8", into = "u8")]
pub enum Level {
    One,
    Two,
    Three,
}

impl Level {
    pub const ALL: [Self; 3] = [Self::One, Self::Two, Self::Three];
}

impl TryFrom<u8> for Level {
    type Error = String;

    fn try_from(level: u8) -> Result<Self, String> {
        match level {
            1 => Ok(Self::One),
            2 => Ok(Self::Two),
            3 => Ok(Self::Three),
            _ => Err(format!("level {level} is not 1, 2 or 3")),
        }
    }
}

impl From<Level> for u8 {
    fn from(level: Level) -> Self {
        match level {
            Level::One => 1,
            Level::Two => 2,
            Level::Three => 3,
        }
    }
}

/// What was tested. Two efforts are two configurations; two accounts of one service share one.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize, Serialize)]
pub struct Configuration {
    pub service: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The version text of the service's CLI.
    pub cli: String,
}

impl Configuration {
    /// A readable name, used to break ties. Compare configurations themselves for equality.
    pub fn id(&self) -> String {
        let effort = self.effort.as_deref().unwrap_or("default");
        format!("{}:{}:{effort}:{}", self.service, self.model, self.cli)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Panel {
    Public,
    Fresh,
}

/// How a run ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Finished,
    AgentTimeout,
    InvalidSubmission,
    ScopeViolation,
    AgentBudgetExhausted,
    ProviderUnavailable,
    InfraError,
    CheckerError,
}

/// Who produced an observation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    Shipped,
    Local,
    Imported,
}

/// Objectives met, a diagnostic only: a delivery is usable or not.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
pub struct Coverage {
    pub met: u32,
    pub total: u32,
}

/// One graded run.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct Observation {
    /// Always [`VERSION`].
    pub v: u32,
    pub edition: String,
    pub panel: Panel,
    pub batch: String,
    pub problem: String,
    /// The scenario the problem came from.
    pub cluster: String,
    pub family: Family,
    pub level: Level,
    pub config: Configuration,
    /// The model that really answered, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<String>,
    /// 0 for the first run of the problem.
    pub repeat: u32,
    pub status: Status,
    /// `None` when the run gives no verdict.
    pub usable: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<Coverage>,
    /// Objectives claimed done that were not.
    pub false_done: u32,
    pub seconds: f64,
    pub source: Source,
    pub at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_sha256: Option<String>,
}

impl Observation {
    /// The rules the types do not already enforce.
    pub fn validate(&self) -> Result<()> {
        ensure!(self.v == VERSION, "unknown version {}", self.v);
        check_edition(&self.edition)?;
        if let Some(Coverage { met, total }) = self.coverage {
            ensure!(met <= total, "coverage says {met} met of {total}");
        }
        ensure!(
            self.seconds.is_finite() && self.seconds >= 0.0,
            "seconds must be zero or more"
        );
        let fits = match self.status {
            Status::Finished => self.usable.is_some(),
            Status::ProviderUnavailable | Status::InfraError | Status::CheckerError => {
                self.usable.is_none()
            }
            Status::AgentTimeout
            | Status::InvalidSubmission
            | Status::ScopeViolation
            | Status::AgentBudgetExhausted => self.usable == Some(false),
        };
        ensure!(
            fits,
            "usable = {:?} does not fit status {:?}",
            self.usable,
            self.status
        );
        Ok(())
    }

    fn answered_by_another(&self) -> bool {
        self.answered_by
            .as_deref()
            .is_some_and(|model| !model.is_empty() && model != self.config.model)
    }
}

/// An edition names a file, so it may not lead anywhere else on any system.
fn check_edition(edition: &str) -> Result<()> {
    let plain = edition.starts_with(|c: char| c.is_ascii_alphanumeric())
        && !edition.ends_with('.')
        && edition
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
    ensure!(
        plain,
        "edition {edition:?} is not a plain file name (letters, digits, `-`, `_` and `.`)"
    );
    Ok(())
}

fn parse_line(line: &[u8]) -> Result<Observation> {
    let value: Value = serde_json::from_slice(line).context("not valid JSON")?;
    // Checked first: another version may give the other fields another meaning.
    let version = value.get("v").context("the version `v` is missing")?;
    ensure!(
        version.as_u64() == Some(u64::from(VERSION)),
        "unknown version {version}"
    );
    let observation: Observation = serde_json::from_value(value)?;
    observation.validate()?;
    Ok(observation)
}

/// Where a line was read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// The edition's file in the store.
    File,
    /// The built-in text at this index.
    BuiltIn(usize),
}

/// A line that was skipped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BadLine {
    pub origin: Origin,
    /// Counted from 1.
    pub line: usize,
    pub reason: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Loaded {
    pub observations: Vec<Observation>,
    pub bad_lines: Vec<BadLine>,
}

impl Loaded {
    fn read(&mut self, origin: Origin, text: &[u8], edition: &str) {
        for (index, line) in text.split(|byte| *byte == b'\n').enumerate() {
            if line.trim_ascii().is_empty() {
                continue;
            }
            let reason = match parse_line(line) {
                Ok(observation) if observation.edition == edition => {
                    self.observations.push(observation);
                    continue;
                }
                // A built-in text may hold several editions; a file holds only its own.
                Ok(_) if origin != Origin::File => continue,
                Ok(other) => format!("edition {:?} is not this file's", other.edition),
                Err(error) => format!("{error:#}"),
            };
            self.bad_lines.push(BadLine {
                origin,
                line: index + 1,
                reason,
            });
        }
    }
}

/// The folder of observations: one JSON Lines file per edition.
#[derive(Clone, Debug)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    /// The `scores` folder inside roomia's config folder.
    pub fn open() -> Result<Self> {
        let root = crate::quota::config_root().context("HOME or XDG_CONFIG_HOME is required")?;
        Ok(Self::at(root.join("scores")))
    }

    pub fn at(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, edition: &str) -> Result<PathBuf> {
        check_edition(edition)?;
        Ok(self.dir.join(format!("{edition}.jsonl")))
    }

    /// Add one observation at the end of its edition's file. Existing lines are kept as they
    /// are, bad ones included.
    pub fn append(&self, observation: &Observation) -> Result<()> {
        observation.validate()?;
        let path = self.path(&observation.edition)?;
        fs::create_dir_all(&self.dir)?;
        // The data file is replaced on every write, so the lock needs a file of its own.
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))?;
        lock.lock_file()?;
        let _guard = UnlockOnDrop(lock);
        let mut text = read_or_empty(&path)?;
        if !text.is_empty() && !text.ends_with(b"\n") {
            text.push(b'\n');
        }
        serde_json::to_writer(&mut text, observation)?;
        text.push(b'\n');
        atomic_write(&path, &text)
    }

    /// The newest edition with a file in the store. `None` without one.
    pub fn newest_edition(&self) -> io::Result<Option<String>> {
        let files = match fs::read_dir(&self.dir) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            files => files?,
        };
        Ok(newest(files.flatten().filter_map(|file| {
            let name = file.file_name().into_string().ok()?;
            name.strip_suffix(".jsonl").map(str::to_owned)
        })))
    }

    /// The observations of `edition` in `built_in` texts and in the store. A bad line is
    /// reported and skipped; a missing file is an empty one.
    pub fn load(&self, edition: &str, built_in: &[&str]) -> Result<Loaded> {
        let path = self.path(edition)?;
        let mut loaded = Loaded::default();
        for (index, text) in built_in.iter().enumerate() {
            loaded.read(Origin::BuiltIn(index), text.as_bytes(), edition);
        }
        let text = read_or_empty(&path).with_context(|| format!("reading {}", path.display()))?;
        loaded.read(Origin::File, &text, edition);
        Ok(loaded)
    }
}

/// Numbers in the name compare as numbers, so `2026.10` is after `2026.9`.
fn newest(editions: impl Iterator<Item = String>) -> Option<String> {
    editions.max_by_key(|edition| {
        edition
            .split(|c: char| !c.is_alphanumeric())
            .map(|part| (part.parse::<u64>().unwrap_or(0), part.to_owned()))
            .collect::<Vec<_>>()
    })
}

fn read_or_empty(path: &Path) -> io::Result<Vec<u8>> {
    match fs::read(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        result => result,
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct Tally {
    n: u32,
    usable: u32,
}

impl Tally {
    fn rate(self) -> Option<f64> {
        (self.n > 0).then(|| f64::from(self.usable) / f64::from(self.n))
    }
}

/// Counts per level and family.
#[derive(Clone, Copy, Debug, Default)]
struct Tallies([[Tally; Family::COUNT]; Level::ALL.len()]);

impl Tallies {
    fn get(&self, level: Level, family: Family) -> Tally {
        self.0[level as usize][family as usize]
    }

    fn record(&mut self, level: Level, family: Family, usable: bool) {
        let tally = &mut self.0[level as usize][family as usize];
        tally.n += 1;
        tally.usable += u32::from(usable);
    }

    fn add(&mut self, other: &Self) {
        for (tally, other) in self.0.iter_mut().flatten().zip(other.0.iter().flatten()) {
            tally.n += other.n;
            tally.usable += other.usable;
        }
    }

    fn total(&self) -> Tally {
        let mut total = Tally::default();
        for tally in self.0.iter().flatten() {
            total.n += tally.n;
            total.usable += tally.usable;
        }
        total
    }

    fn level_n(&self, level: Level) -> u32 {
        self.0[level as usize].iter().map(|tally| tally.n).sum()
    }

    /// The usable share at a level, every measured family weighing the same.
    fn level_rate(&self, level: Level) -> Option<f64> {
        let families = self.0[level as usize].iter();
        mean(families.filter_map(|tally| tally.rate()))
    }

    /// The mean of the measured levels.
    fn rate(&self) -> Option<f64> {
        let levels = Level::ALL.map(|level| self.level_rate(level));
        mean(levels.into_iter().flatten())
    }

    /// The number of equally weighted runs that would be as informative as these, given the
    /// weights in [`Self::rate`]. It is the plain count when every group has the same size.
    fn effective_n(&self) -> f64 {
        let measured = |row: &[Tally]| row.iter().filter(|tally| tally.n > 0).count() as f64;
        let levels = self.0.iter().filter(|row| measured(*row) > 0.0).count() as f64;
        let variance: f64 = self
            .0
            .iter()
            .flat_map(|row| {
                let weight = 1.0 / (levels * measured(row));
                row.iter()
                    .filter(|tally| tally.n > 0)
                    .map(move |tally| weight * weight / f64::from(tally.n))
            })
            .sum();
        1.0 / variance
    }
}

fn mean(values: impl Iterator<Item = f64>) -> Option<f64> {
    let mut count = 0.0;
    let mut sum = 0.0;
    for value in values {
        count += 1.0;
        sum += value;
    }
    (count > 0.0).then_some(sum / count)
}

/// Observations of the asked configuration and kind of task that a note does not use. Each is
/// counted once, under the first reason that applies, in this order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LeftOut {
    pub other_edition: u32,
    /// The provider, the test setup or the checker failed.
    pub no_verdict: u32,
    /// Repeated runs of a problem.
    pub repeated: u32,
    /// Another model answered.
    pub other_model: u32,
}

#[derive(Default)]
struct Counted<'a> {
    tallies: Tallies,
    clusters: BTreeMap<&'a str, Tallies>,
    left_out: LeftOut,
}

fn count<'a>(
    observations: &'a [Observation],
    edition: &str,
    config: &Configuration,
    levels: &[Level],
    families: &[Family],
) -> Counted<'a> {
    let mut counted = Counted::default();
    for run in observations {
        let asked =
            run.config == *config && levels.contains(&run.level) && families.contains(&run.family);
        if !asked {
            continue;
        }
        let left_out = &mut counted.left_out;
        if run.edition != edition {
            left_out.other_edition += 1;
            continue;
        }
        let Some(usable) = run.usable else {
            left_out.no_verdict += 1;
            continue;
        };
        if run.repeat != 0 {
            left_out.repeated += 1;
        } else if run.answered_by_another() {
            left_out.other_model += 1;
        } else {
            counted.tallies.record(run.level, run.family, usable);
            counted
                .clusters
                .entry(&run.cluster)
                .or_default()
                .record(run.level, run.family, usable);
        }
    }
    counted
}

/// A 95% interval, in percent.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct Interval {
    pub low: f64,
    pub high: f64,
}

/// What was measured for one configuration and kind of task.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Note {
    /// Observations used.
    pub n: u32,
    pub usable: u32,
    /// The balanced share of usable deliveries, 0 to 100. `None` when nothing was measured. It
    /// differs from `usable / n` when families or levels have different counts.
    pub percent: Option<f64>,
    /// Distinct scenarios behind the observations.
    pub clusters: usize,
    pub interval: Option<Interval>,
    pub provisional: bool,
    /// Asked for but without observations, so not part of `percent`.
    pub missing: Vec<(Level, Family)>,
    pub left_out: LeftOut,
}

impl Note {
    /// The note in a few words, as the menu shows it.
    pub fn words(&self) -> String {
        match self.percent {
            Some(percent) => {
                let few = if self.n < FEW { " ?" } else { "" };
                format!("{percent:.0}% of {}{few}", self.n)
            }
            None => "not tested".to_owned(),
        }
    }
}

/// The CLI version of the latest test of this model and effort, empty without one. Results are
/// kept per version, and roomia does not know the installed one without running the CLI.
pub fn latest_cli(
    observations: &[Observation],
    service: &str,
    model: &str,
    effort: Option<&str>,
) -> String {
    observations
        .iter()
        .filter(|run| {
            run.config.service == service
                && run.config.model == model
                && run.config.effort.as_deref() == effort
        })
        .max_by_key(|run| run.at)
        .map(|run| run.config.cli.clone())
        .unwrap_or_default()
}

/// The note of `config` in `edition`. Without a level, the measured levels weigh the same;
/// within a level, the measured families do. `family` must belong to `category` to match.
pub fn note(
    observations: &[Observation],
    edition: &str,
    config: &Configuration,
    category: Category,
    level: Option<Level>,
    family: Option<Family>,
) -> Note {
    let levels = level.map_or_else(|| Level::ALL.to_vec(), |level| vec![level]);
    let families: Vec<Family> = category
        .families()
        .iter()
        .copied()
        .filter(|known| family.is_none_or(|only| only == *known))
        .collect();
    let counted = count(observations, edition, config, &levels, &families);
    let total = counted.tallies.total();
    let mut missing = Vec::new();
    for level in &levels {
        for family in &families {
            if counted.tallies.get(*level, *family).n == 0 {
                missing.push((*level, *family));
            }
        }
    }
    Note {
        n: total.n,
        usable: total.usable,
        percent: counted.tallies.rate().map(|rate| rate * 100.0),
        clusters: counted.clusters.len(),
        interval: interval(&counted),
        provisional: is_provisional(),
        missing,
        left_out: counted.left_out,
    }
}

/// Always true for now: a note stops being provisional only after a paired comparison on the
/// same problems, and none exists yet.
fn is_provisional() -> bool {
    true
}

fn interval(counted: &Counted) -> Option<Interval> {
    let rate = counted.tallies.rate()?;
    let clusters: Vec<&Tallies> = counted.clusters.values().collect();
    if clusters.iter().all(|cluster| cluster.total().n == 1) {
        return Some(wilson(rate, counted.tallies.effective_n()));
    }
    let mut state = SEED;
    let mut rates: Vec<f64> = (0..RESAMPLES)
        .filter_map(|_| {
            let mut sample = Tallies::default();
            for _ in 0..clusters.len() {
                let pick = next_random(&mut state) % clusters.len() as u64;
                sample.add(clusters[pick as usize]);
            }
            sample.rate()
        })
        .collect();
    rates.sort_by(f64::total_cmp);
    let (first, last) = (*rates.first()?, *rates.last()?);
    if last - first < 1e-9 {
        // Clusters that all agree, or a single one, leave the bootstrap nothing to vary. Its
        // zero width would claim certainty, so count each cluster as one run instead.
        return Some(wilson(rate, clusters.len() as f64));
    }
    let tail = rates.len() / 40;
    Some(Interval {
        low: rates[tail] * 100.0,
        high: rates[rates.len() - 1 - tail] * 100.0,
    })
}

/// The Wilson score interval of a rate seen in `n` runs.
fn wilson(rate: f64, n: f64) -> Interval {
    let z2 = Z * Z;
    let scale = 1.0 + z2 / n;
    let centre = (rate + z2 / (2.0 * n)) / scale;
    let half = Z / scale * (rate * (1.0 - rate) / n + z2 / (4.0 * n * n)).sqrt();
    Interval {
        low: (centre - half).max(0.0) * 100.0,
        high: (centre + half).min(1.0) * 100.0,
    }
}

/// SplitMix64: enough to pick clusters, and reproducible without a dependency.
fn next_random(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

/// What one delegation would take from the account's quota.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cost {
    Free,
    /// Percent points of the tightest quota window: the predicted use and what is left.
    Points {
        predicted: f64,
        remaining: f64,
    },
    Unknown,
}

/// A configuration on an account that could take the task.
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub config: Configuration,
    pub account: String,
    pub cost: Cost,
    /// No quota left.
    pub exhausted: bool,
}

/// A candidate with the numbers behind its place. They estimate what one delegation spends, and
/// do not say that one model is better than another.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Row {
    pub config: Configuration,
    pub account: String,
    /// The estimated chance of a usable delivery, 0 to 1.
    pub p: f64,
    /// The predicted share of the quota left, 0 to 1. `None` when unknown.
    pub c: Option<f64>,
    /// `c` plus the expected cost of a failure. `None` when `c` is unknown.
    pub spend: Option<f64>,
    /// Observations at the asked level.
    pub n: u32,
    /// Whether there is any observation at the asked level.
    pub tested: bool,
    /// Without quota: listed, never the winner.
    pub exhausted: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Recommendation {
    /// Every candidate: lowest spend first, then unknown costs, then exhausted ones.
    pub rows: Vec<Row>,
}

impl Recommendation {
    /// The recommended candidate, if any has quota.
    pub fn winner(&self) -> Option<&Row> {
        self.rows.first().filter(|row| !row.exhausted)
    }
}

/// Order the candidates by the expected spend of one delegation, recovery included.
/// `failure_cost` is normally [`DEFAULT_FAILURE_COST`].
pub fn recommend(
    observations: &[Observation],
    edition: &str,
    category: Category,
    level: Level,
    candidates: &[Candidate],
    failure_cost: f64,
) -> Recommendation {
    struct Ranked {
        row: Row,
        /// The spend, or only its failure part when the cost is unknown.
        rank: f64,
        remaining: f64,
        id: String,
    }

    let mut ranked: Vec<Ranked> = candidates
        .iter()
        .map(|candidate| {
            let config = &candidate.config;
            let families = category.families();
            let counted = count(observations, edition, config, &Level::ALL, families);
            let p = chance(&counted.tallies, level);
            let n = counted.tallies.level_n(level);
            let (c, remaining) = match candidate.cost {
                Cost::Free => (Some(0.0), f64::INFINITY),
                Cost::Points {
                    predicted,
                    remaining,
                } => {
                    let known = predicted.is_finite()
                        && predicted >= 0.0
                        && remaining.is_finite()
                        && remaining > 0.0;
                    (known.then_some(predicted / remaining), remaining)
                }
                Cost::Unknown => (None, 0.0),
            };
            // Nothing left is exhausted, whatever the flag says.
            let used_up = matches!(candidate.cost, Cost::Points { .. }) && remaining <= 0.0;
            let failure = (1.0 - p) * failure_cost;
            Ranked {
                rank: c.unwrap_or(0.0) + failure,
                remaining,
                id: config.id(),
                row: Row {
                    config: config.clone(),
                    account: candidate.account.clone(),
                    p,
                    c,
                    spend: c.map(|c| c + failure),
                    n,
                    tested: n > 0,
                    exhausted: candidate.exhausted || used_up,
                },
            }
        })
        .collect();
    ranked.sort_by(|a, b| {
        let group = |ranked: &Ranked| (ranked.row.exhausted, ranked.row.c.is_none());
        group(a)
            .cmp(&group(b))
            .then_with(|| a.rank.total_cmp(&b.rank))
            .then_with(|| b.remaining.total_cmp(&a.remaining))
            .then_with(|| a.id.cmp(&b.id))
            .then_with(|| a.row.account.cmp(&b.row.account))
    });
    Recommendation {
        rows: ranked.into_iter().map(|ranked| ranked.row).collect(),
    }
}

/// The chance of a usable delivery at `level`, smoothed towards one half. A thinly tested level
/// borrows from the levels next to it; an untested one borrows nothing.
fn chance(tallies: &Tallies, level: Level) -> f64 {
    let Some(rate) = tallies.level_rate(level) else {
        return 0.5;
    };
    let n = f64::from(tallies.level_n(level));
    let mut m = 0.0;
    let mut smoothed = Vec::new();
    for near in Level::ALL {
        if (near as usize).abs_diff(level as usize) == 1
            && let Some(rate) = tallies.level_rate(near)
        {
            let k = f64::from(tallies.level_n(near));
            m += k;
            smoothed.push((k * rate + 1.0) / (k + 2.0));
        }
    }
    let q = mean(smoothed.into_iter()).unwrap_or(0.0);
    let w = (m / FULL_LEVEL).min(1.0) * (1.0 - n / FULL_LEVEL).max(0.0);
    (n * rate + 1.0 + w * q) / (n + 2.0 + w)
}

#[cfg(test)]
mod tests {
    use super::*;

    const EDITION: &str = "2026.1";

    fn config(model: &str) -> Configuration {
        Configuration {
            service: "claude".to_owned(),
            model: model.to_owned(),
            effort: Some("medium".to_owned()),
            cli: "2.1.0".to_owned(),
        }
    }

    fn run(model: &str, family: Family, level: Level, usable: bool, cluster: &str) -> Observation {
        Observation {
            v: VERSION,
            edition: EDITION.to_owned(),
            panel: Panel::Public,
            batch: "b1".to_owned(),
            problem: format!("{cluster}-problem"),
            cluster: cluster.to_owned(),
            family,
            level,
            config: config(model),
            answered_by: None,
            repeat: 0,
            status: Status::Finished,
            usable: Some(usable),
            coverage: Some(Coverage { met: 1, total: 2 }),
            false_done: 0,
            seconds: 61.5,
            source: Source::Local,
            at: "2026-12-28T10:00:00Z".parse().unwrap(),
            evidence_sha256: None,
        }
    }

    /// `n` runs in separate clusters, the first `usable` of them usable.
    fn runs(model: &str, family: Family, level: Level, usable: u32, n: u32) -> Vec<Observation> {
        (0..n)
            .map(|index| {
                let cluster = format!("{family:?}-{level:?}-{index}");
                run(model, family, level, index < usable, &cluster)
            })
            .collect()
    }

    fn candidate(model: &str, cost: Cost) -> Candidate {
        Candidate {
            config: config(model),
            account: "claude2".to_owned(),
            cost,
            exhausted: false,
        }
    }

    fn points(predicted: f64, remaining: f64) -> Cost {
        Cost::Points {
            predicted,
            remaining,
        }
    }

    fn plan(data: &[Observation], level: Level, candidates: &[Candidate]) -> Recommendation {
        recommend(
            data,
            EDITION,
            Category::Plan,
            level,
            candidates,
            DEFAULT_FAILURE_COST,
        )
    }

    fn plan_note(data: &[Observation]) -> Note {
        let level = Some(Level::Two);
        note(data, EDITION, &config("m"), Category::Plan, level, None)
    }

    fn winner(recommendation: &Recommendation) -> &str {
        &recommendation.winner().unwrap().config.model
    }

    #[track_caller]
    fn close(actual: f64, expected: f64, tolerance: f64) {
        assert!(
            (actual - expected).abs() <= tolerance,
            "{actual} is not {expected}"
        );
    }

    #[test]
    fn spend_matches_the_worked_examples() {
        for (usable, n, cost, expected) in [
            (2, 9, Cost::Free, 2.18),
            (8, 9, points(1.0, 100.0), 1.55),
            (7, 9, points(1.0, 100.0), 1.82),
            (8, 9, points(1.5, 50.0), 3.55),
            (0, 0, points(1.0, 100.0), 2.50),
            (5, 9, points(1.0, 100.0), 2.36),
        ] {
            let data = runs("m", Family::Plan, Level::Two, usable, n);
            let result = plan(&data, Level::Two, &[candidate("m", cost)]);
            let row = result.winner().unwrap();
            close(row.spend.unwrap() * 100.0, expected, 0.0051);
            assert_eq!((row.n, row.tested), (n, n > 0));
        }
    }

    #[test]
    fn a_thin_level_borrows_only_from_the_level_next_to_it() {
        let mut data = runs("m", Family::Plan, Level::Three, 1, 3);
        data.extend(runs("m", Family::Plan, Level::Two, 8, 9));
        // Two levels away, so it must not matter.
        data.extend(runs("m", Family::Plan, Level::One, 0, 9));
        let result = plan(&data, Level::Three, &[candidate("m", Cost::Free)]);
        close(result.rows[0].p, 0.4492, 0.00005);
    }

    #[test]
    fn an_untested_level_does_not_borrow() {
        let data = runs("m", Family::Plan, Level::Two, 9, 9);
        let result = plan(&data, Level::Three, &[candidate("m", Cost::Free)]);
        assert_eq!(result.rows[0].p, 0.5);
        assert!(!result.rows[0].tested);
    }

    #[test]
    fn recommends_the_cheapest_when_nothing_was_tested() {
        let candidates = [
            candidate("a", points(3.0, 100.0)),
            candidate("b", points(1.0, 100.0)),
            candidate("c", Cost::Unknown),
        ];
        let result = plan(&[], Level::One, &candidates);
        assert_eq!(winner(&result), "b");
        assert!(result.rows.iter().all(|row| !row.tested && row.n == 0));
        assert_eq!(result.rows[2].config.model, "c");
        assert_eq!((result.rows[2].c, result.rows[2].spend), (None, None));
    }

    #[test]
    fn an_exhausted_candidate_never_wins() {
        let data = runs("a", Family::Plan, Level::One, 9, 9);
        let mut flagged = candidate("a", Cost::Free);
        flagged.exhausted = true;
        let empty = candidate("b", points(1.0, 0.0));
        let result = plan(&data, Level::One, &[flagged.clone(), empty.clone()]);
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.winner(), None);

        let unknown = candidate("c", Cost::Unknown);
        let result = plan(&data, Level::One, &[flagged, empty, unknown]);
        assert_eq!(winner(&result), "c");
        assert_eq!(result.rows.len(), 3);
    }

    #[test]
    fn ties_go_to_more_quota_then_to_the_id() {
        let candidates = [
            candidate("a", points(1.0, 50.0)),
            candidate("c", points(2.0, 100.0)),
            candidate("b", points(2.0, 100.0)),
        ];
        let result = plan(&[], Level::One, &candidates);
        let order: Vec<&str> = result
            .rows
            .iter()
            .map(|row| row.config.model.as_str())
            .collect();
        assert_eq!(order, ["b", "c", "a"]);
    }

    #[test]
    fn families_weigh_the_same_whatever_their_count() {
        let mut data = runs("m", Family::Code, Level::One, 9, 9);
        data.extend(runs("m", Family::Operate, Level::One, 0, 1));
        let tested = config("m");
        let build = |level, family| note(&data, EDITION, &tested, Category::Build, level, family);
        let both = build(Some(Level::One), None);
        assert_eq!((both.n, both.usable, both.clusters), (10, 9, 10));
        assert_eq!(both.percent, Some(50.0));
        assert!(both.missing.is_empty() && both.provisional);
        let interval = both.interval.unwrap();
        assert!(interval.low < 50.0 && interval.high > 50.0);

        let code = build(Some(Level::One), Some(Family::Code));
        assert_eq!((code.n, code.percent), (9, Some(100.0)));

        let candidates = [candidate("m", Cost::Free)];
        let result = recommend(
            &data,
            EDITION,
            Category::Build,
            Level::One,
            &candidates,
            DEFAULT_FAILURE_COST,
        );
        close(result.rows[0].p, 0.5, 1e-9);
    }

    #[test]
    fn levels_weigh_the_same_and_unmeasured_ones_are_named() {
        let mut data = runs("m", Family::Plan, Level::One, 8, 8);
        data.extend(runs("m", Family::Plan, Level::Two, 1, 2));
        let all = note(&data, EDITION, &config("m"), Category::Plan, None, None);
        assert_eq!(all.percent, Some(75.0));
        assert_eq!(all.missing, [(Level::Three, Family::Plan)]);
    }

    #[test]
    fn nothing_measured_gives_no_percent() {
        let empty = plan_note(&[]);
        assert_eq!((empty.n, empty.percent, empty.interval), (0, None, None));
        assert_eq!(empty.missing, [(Level::Two, Family::Plan)]);
    }

    #[test]
    fn runs_that_do_not_count_are_left_out_with_the_reason() {
        let mut data = runs("m", Family::Plan, Level::Two, 6, 6);
        data[0].answered_by = Some("other".to_owned());
        data[1].answered_by = Some("m".to_owned());
        data[2].repeat = 1;
        data[3].status = Status::InfraError;
        data[3].usable = None;
        data[4].edition = "2025.1".to_owned();
        let result = plan_note(&data);
        assert_eq!(result.n, 2);
        assert_eq!(
            result.left_out,
            LeftOut {
                other_edition: 1,
                no_verdict: 1,
                repeated: 1,
                other_model: 1,
            }
        );
        let ranked = plan(&data, Level::Two, &[candidate("m", Cost::Free)]);
        assert_eq!(ranked.rows[0].n, 2);
    }

    #[test]
    fn single_run_clusters_use_wilson() {
        let data = runs("m", Family::Plan, Level::Two, 8, 9);
        let interval = plan_note(&data).interval.unwrap();
        close(interval.low, 56.5, 0.05);
        close(interval.high, 98.0, 0.05);
    }

    #[test]
    fn larger_clusters_use_a_reproducible_bootstrap() {
        let mut data = Vec::new();
        for (cluster, verdicts) in [
            ("a", [true, true]),
            ("b", [true, false]),
            ("c", [false, false]),
            ("d", [true, true]),
        ] {
            for usable in verdicts {
                data.push(run("m", Family::Plan, Level::Two, usable, cluster));
            }
        }
        let first = plan_note(&data);
        assert_eq!((first.n, first.clusters), (8, 4));
        let interval = first.interval.unwrap();
        assert!(interval.low < 62.5 && interval.high > 62.5);
        data.reverse();
        assert_eq!(plan_note(&data), first);
    }

    #[test]
    fn clusters_that_agree_do_not_claim_certainty() {
        let data: Vec<Observation> = ["a", "a", "b", "b"]
            .into_iter()
            .map(|cluster| run("m", Family::Plan, Level::Two, true, cluster))
            .collect();
        let interval = plan_note(&data).interval.unwrap();
        close(interval.low, 34.2, 0.05);
        close(interval.high, 100.0, 1e-9);
    }

    #[test]
    fn a_bad_line_does_not_lose_the_file() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::at(dir.path().join("scores"));
        assert_eq!(store.load(EDITION, &[])?, Loaded::default());

        let good = run("m", Family::Plan, Level::Two, true, "a");
        let edited = |field: &str, value: Value| -> Result<String> {
            let mut line = serde_json::to_value(&good)?;
            line[field] = value;
            Ok(line.to_string())
        };
        let lines = [
            edited("a_later_field", 1.into())?,
            "not json".to_owned(),
            edited("v", 2.into())?,
            edited("level", 4.into())?,
            edited("coverage", serde_json::json!({"met": 3, "total": 2}))?,
            edited("usable", Value::Null)?,
            edited("status", "agent_timeout".into())?,
            edited("edition", "other".into())?,
            // Cut short, as by a full disk; the next append must not join it.
            "{\"v\":1".to_owned(),
        ];
        fs::create_dir_all(store.dir())?;
        fs::write(store.path(EDITION)?, lines.join("\n"))?;
        store.append(&good)?;

        let loaded = store.load(EDITION, &[])?;
        assert_eq!(loaded.observations, [good.clone(), good.clone()]);
        let bad: Vec<usize> = loaded.bad_lines.iter().map(|bad| bad.line).collect();
        assert_eq!(bad, [2, 3, 4, 5, 6, 7, 8, 9]);
        assert!(loaded.bad_lines[1].reason.contains("unknown version 2"));

        let text = format!("{}\nbroken\n", serde_json::to_string(&good)?);
        let loaded = store.load(EDITION, &["", &text])?;
        assert_eq!(loaded.observations.len(), 3);
        let first = &loaded.bad_lines[0];
        assert_eq!((first.origin, first.line), (Origin::BuiltIn(1), 2));
        Ok(())
    }

    #[test]
    fn invalid_observations_are_not_written() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::at(dir.path().join("scores"));
        let good = run("m", Family::Plan, Level::Two, true, "a");
        for edition in ["", ".", "..", "../x", "a\\b", "C:x", ".hidden", "a."] {
            let mut bad = good.clone();
            bad.edition = edition.to_owned();
            assert!(store.append(&bad).is_err(), "{edition:?}");
            assert!(store.load(edition, &[]).is_err(), "{edition:?}");
        }
        let mut bad = good.clone();
        bad.status = Status::ScopeViolation;
        assert!(store.append(&bad).is_err());
        let mut bad = good;
        bad.status = Status::CheckerError;
        assert!(store.append(&bad).is_err());
        assert!(!store.dir().exists());
        Ok(())
    }

    #[test]
    fn two_writers_do_not_lose_a_line() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::at(dir.path().join("scores"));
        std::thread::scope(|scope| {
            for writer in ["a", "b"] {
                let store = &store;
                scope.spawn(move || {
                    for index in 0..20 {
                        let cluster = format!("{writer}{index}");
                        let line = run("m", Family::Plan, Level::Two, true, &cluster);
                        store.append(&line).unwrap();
                    }
                });
            }
        });
        let loaded = store.load(EDITION, &[])?;
        assert!(loaded.bad_lines.is_empty());
        let clusters: std::collections::BTreeSet<&str> = loaded
            .observations
            .iter()
            .map(|run| run.cluster.as_str())
            .collect();
        assert_eq!((loaded.observations.len(), clusters.len()), (40, 40));
        Ok(())
    }

    #[test]
    fn the_newest_edition_compares_numbers() {
        let editions = ["2026.9", "2026.10", "2025.12"].map(str::to_owned);
        assert_eq!(newest(editions.into_iter()).as_deref(), Some("2026.10"));
    }

    #[test]
    fn every_family_is_listed_under_its_category() {
        let mut count = 0;
        for category in Category::ALL {
            for family in category.families() {
                assert_eq!(family.category(), category);
                count += 1;
            }
        }
        assert_eq!(count, Family::COUNT);
    }
}
