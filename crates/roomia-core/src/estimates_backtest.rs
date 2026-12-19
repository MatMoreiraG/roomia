//! `roomia estimates backtest`: replays the room's job history and ranks ways to predict a job's
//! duration by the spread of their error. It only reports. `Chosen` is what the estimator
//! (`estimates::History::limit`) uses as a job's base, built from the same shared functions
//! (`estimates::leader_factor`, `estimates::blend`, `estimates::dirty_done`).
//!
//! Each job is predicted from the jobs that had finished by the time it was dispatched (walk
//! forward), never from later ones. The error is `ln(actual / predicted)`.

use std::{
    collections::{BTreeMap, HashSet},
    fs,
    path::Path,
};

use chrono::{DateTime, Utc};
use serde_json::Value;

/// A prediction needs at least this many prior jobs in its group.
pub const MIN_PRIOR: usize = 3;
/// The current method looks at this many recent jobs, as `statusline::medians` does.
const RECENT: usize = 10;
/// Standard deviations closer than this count as a tie, broken by simplicity.
const TIE: f64 = 0.02;
/// Weight of a job one step older in the exponentially weighted median.
const EW_DECAY: f64 = 0.8;

/// A job with at most this many changed files can be a small fix. The record holds no line
/// counts, so the file count stands in for "few lines".
const SMALL_FIX_FILES: usize = 2;
/// A small fix also has a task no longer than this many characters (the prompt size; the record
/// keeps the task text, not the full prompt).
const SMALL_FIX_TASK_CHARS: usize = 1500;
/// At this many changed files or more, new code is long.
const LONG_CODE_FILES: usize = 6;
/// A task of this many characters or more also makes new code long.
const LONG_CODE_TASK_CHARS: usize = 4000;
/// Words in a task title that mark test and debug work.
const TEST_DEBUG_WORDS: [&str; 7] = ["fix", "fixes", "test", "tests", "testing", "debug", "flaky"];
/// Changed paths under one of these prefixes count as vault or docs content.
const VAULT_PREFIXES: [&str; 4] = ["vault/", ".roomia/vault/", "docs/", ".roomia/docs/"];

/// What kind of work a job was, by rule from the fields its record holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Category {
    LongNewCode,
    ShortNewCode,
    SmallFix,
    Review,
    Report,
    Vault,
    TestDebug,
}

/// One finished job with a real duration.
#[derive(Clone, Debug)]
pub struct Sample {
    pub id: String,
    pub agent: String,
    pub role: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub task_chars: usize,
    /// The first line of the task, the closest thing the record has to a title.
    pub title: String,
    /// The record's `kind` when it has one (job records usually do not).
    pub kind: Option<String>,
    pub read_only: bool,
    /// Changed paths listed in the record's `changes` text, and how many it says there are.
    pub files: Vec<String>,
    pub files_total: usize,
    /// The leader's estimate, in seconds.
    pub estimate_s: Option<f64>,
    /// When the job was dispatched: what was known then is all a prediction may use.
    pub dispatched: DateTime<Utc>,
    pub finished: DateTime<Utc>,
    pub duration_s: f64,
}

/// Why a job record was left out.
pub fn classify(record: &Value) -> Result<Sample, &'static str> {
    let text = |key: &str| record.get(key).and_then(Value::as_str);
    let time = |key: &str| {
        text(key)
            .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
            .map(|time| time.with_timezone(&Utc))
    };
    let error = text("error").unwrap_or("").to_ascii_lowercase();
    let partial = record.get("partial_work").and_then(Value::as_bool) == Some(true);
    let merge_state = record
        .pointer("/merge/state")
        .and_then(Value::as_str)
        .unwrap_or("");
    let quota = |error: &str| {
        [
            "usage limit",
            "quota",
            "limit reached",
            "hit your",
            "rate limit",
        ]
        .iter()
        .any(|needle| error.contains(needle))
    };
    match text("status").unwrap_or("") {
        "done" => {}
        "blocked" if error.contains("sigkill") => return Err("blocked: gate SIGKILLed"),
        "blocked" if partial => return Err("blocked though work was delivered"),
        "blocked" => return Err("blocked"),
        "limit_hit" => return Err("quota-limited"),
        "timeout" => return Err("timed out"),
        "failed" if error.trim() == "cancelled" || merge_state == "cancelled" => {
            return Err("cancelled");
        }
        "failed" if quota(&error) => return Err("quota-limited"),
        "failed" if error.contains("timed out") => return Err("timed out"),
        "failed" => return Err("failed"),
        "" => return Err("unreadable record"),
        _ => return Err("not finished"),
    }
    if let Some(reason) = crate::estimates::dirty_done(&error, merge_state) {
        return Err(reason);
    }
    let (Some(started), Some(finished)) = (time("started"), time("finished")) else {
        return Err("no finish time");
    };
    let duration_s = (finished - started).num_milliseconds() as f64 / 1000.0;
    if duration_s.is_nan() || duration_s <= 0.0 {
        return Err("no real duration");
    }
    let Some(agent) = text("agent").filter(|agent| !agent.is_empty()) else {
        return Err("unreadable record");
    };
    // Merge queue time was added to `started` when the merge ended (`finish_merge_timing_at`):
    // take it back to get the dispatch time, so no job that finished later leaks in.
    let merge_s = record
        .get("merge_seconds")
        .and_then(Value::as_f64)
        .unwrap_or(0.0);
    let dispatched = started - chrono::Duration::milliseconds((merge_s * 1000.0) as i64);
    let role = text("role")
        .filter(|role| crate::roles::valid_name(role))
        .map(|role| crate::roles::current_name(role).to_owned());
    let (files, files_total) = parse_changes(text("changes").unwrap_or(""));
    Ok(Sample {
        id: text("id").unwrap_or("").to_owned(),
        agent: agent.to_owned(),
        role,
        model: text("model").map(str::to_owned),
        effort: text("effort").map(str::to_owned),
        task_chars: text("task").map_or(0, |task| task.chars().count()),
        title: text("task")
            .and_then(|task| task.lines().next())
            .unwrap_or("")
            .to_owned(),
        kind: text("kind").map(str::to_owned),
        read_only: record.get("read_only").and_then(Value::as_bool) == Some(true),
        files,
        files_total,
        estimate_s: record
            .get("estimate")
            .and_then(Value::as_f64)
            .filter(|minutes| *minutes > 0.0)
            .map(|minutes| minutes * 60.0),
        dispatched,
        finished,
        duration_s,
    })
}

/// The paths in a record's `changes` text (`a, b` or `N paths: a, b and M more (see ...)`, as
/// `workspace_diff::summary` writes it) and the total count. Only the first line is read.
fn parse_changes(text: &str) -> (Vec<String>, usize) {
    let line = text.lines().next().unwrap_or("").trim();
    if line.is_empty() {
        return (Vec::new(), 0);
    }
    let (claimed, list) = match line.split_once(" paths: ") {
        Some((count, rest)) if count.parse::<usize>().is_ok() => (count.parse().unwrap_or(0), rest),
        _ => (0, line),
    };
    let list = match list.rfind(" and ") {
        Some(at) if claimed > 0 && list[at..].contains(" more (see ") => &list[..at],
        _ => list,
    };
    let files: Vec<String> = list
        .split(", ")
        .map(|path| path.trim().to_owned())
        .collect();
    let total = claimed.max(files.len());
    (files, total)
}

/// The words of a title, lowercased.
fn title_words(title: &str) -> impl Iterator<Item = String> + '_ {
    title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
}

/// Assigns a job its category by rule. The order matters: what the role, kind, files and reply
/// already say wins over the title words, which only separate test and debug work from code.
pub fn category(job: &Sample) -> Category {
    let read_only_kind = job.kind.as_deref().is_some_and(|kind| {
        matches!(
            kind.to_ascii_lowercase().as_str(),
            "review" | "read_only" | "read-only" | "readonly"
        )
    });
    if job.read_only || read_only_kind || job.role.as_deref() == Some("intern") {
        return Category::Review;
    }
    if job.files_total == 0 {
        return Category::Report;
    }
    if !job.files.is_empty()
        && job
            .files
            .iter()
            .all(|file| VAULT_PREFIXES.iter().any(|prefix| file.starts_with(prefix)))
    {
        return Category::Vault;
    }
    if title_words(&job.title).any(|word| TEST_DEBUG_WORDS.contains(&word.as_str())) {
        return Category::TestDebug;
    }
    if job.files_total >= LONG_CODE_FILES || job.task_chars >= LONG_CODE_TASK_CHARS {
        Category::LongNewCode
    } else if job.files_total <= SMALL_FIX_FILES && job.task_chars <= SMALL_FIX_TASK_CHARS {
        Category::SmallFix
    } else {
        Category::ShortNewCode
    }
}

/// Kept samples, oldest dispatch first, and the number of jobs dropped per reason.
pub fn load(room: &Path) -> (Vec<Sample>, BTreeMap<&'static str, usize>) {
    let mut samples = Vec::new();
    let mut dropped = BTreeMap::new();
    for entry in fs::read_dir(room.join("jobs"))
        .into_iter()
        .flatten()
        .flatten()
    {
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let record = fs::read(&path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok());
        match record.as_ref().map(classify) {
            Some(Ok(sample)) => samples.push(sample),
            Some(Err(reason)) => *dropped.entry(reason).or_insert(0) += 1,
            None => *dropped.entry("unreadable record").or_insert(0) += 1,
        }
    }
    sort(&mut samples);
    (samples, dropped)
}

fn sort(samples: &mut [Sample]) {
    samples.sort_by(|a, b| a.dispatched.cmp(&b.dispatched).then(a.id.cmp(&b.id)));
}

/// A way to predict a job's duration, for the report's comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Algo {
    /// Median of the agent's last 10 jobs in the same role (`statusline::medians`).
    Current,
    Global,
    Agent,
    AgentModelEffort,
    /// OLS of ln(duration) on ln(task chars), per agent.
    Regression,
    /// global -> agent -> agent+model+effort, each level shrunk by n/(n+k) in log space.
    Hierarchical(u32),
    /// Weighted median of the agent's last 10 jobs, weight 0.8^age.
    EwMedian,
    LeaderEstimate,
    /// What roomia measured a job against before the backtest: the leader's estimate, else the
    /// current median.
    RoomiaBase,
    /// The leader's estimate times the agent's leader factor (`estimates::leader_factor`), only
    /// once the agent has enough earlier clean jobs with an estimate.
    LeaderAgentFactor,
    /// What roomia measures a job against now (`estimates::History::limit`): the estimate times
    /// the agent factor (the bare estimate before there is one), else the blend k=3, else the
    /// agent's role median.
    Chosen,
    /// Median of earlier jobs with the same [`category`] and agent, else the same category, else
    /// all earlier jobs.
    Category,
}

/// Every algorithm the report ranks, in the order they are first shown.
pub const ALGOS: [Algo; 14] = [
    Algo::Current,
    Algo::Global,
    Algo::Agent,
    Algo::AgentModelEffort,
    Algo::Regression,
    Algo::Hierarchical(3),
    Algo::Hierarchical(5),
    Algo::Hierarchical(10),
    Algo::EwMedian,
    Algo::LeaderEstimate,
    Algo::RoomiaBase,
    Algo::LeaderAgentFactor,
    Algo::Chosen,
    Algo::Category,
];

/// The algorithms that use the leader's estimate, left out of the history-only table.
fn uses_estimate(algo: Algo) -> bool {
    matches!(
        algo,
        Algo::LeaderEstimate | Algo::RoomiaBase | Algo::LeaderAgentFactor | Algo::Chosen
    )
}

impl Algo {
    /// The algorithm's short name for the report's table.
    pub fn name(self) -> String {
        match self {
            Self::Current => "current (agent+role, last 10)".into(),
            Self::Global => "global median".into(),
            Self::Agent => "agent median".into(),
            Self::AgentModelEffort => "agent+model+effort median".into(),
            Self::Regression => "agent log-log regression".into(),
            Self::Hierarchical(k) => format!("hierarchical k={k}"),
            Self::EwMedian => "agent EW median (last 10)".into(),
            Self::LeaderEstimate => "leader estimate (ref)".into(),
            Self::RoomiaBase => "estimate else current (ref)".into(),
            Self::LeaderAgentFactor => "leader x agent factor".into(),
            Self::Chosen => "chosen: est x factor else hier k=3".into(),
            Self::Category => "category".into(),
        }
    }

    /// Lower is simpler; breaks ties in standard deviation.
    pub fn simplicity(self) -> u32 {
        match self {
            Self::LeaderEstimate => 0,
            Self::Global => 1,
            Self::Agent => 2,
            Self::Current => 3,
            Self::AgentModelEffort => 4,
            Self::Category => 5,
            Self::RoomiaBase => 5,
            Self::LeaderAgentFactor => 5,
            Self::Chosen => 6,
            Self::EwMedian => 6,
            Self::Hierarchical(k) => 7 + k,
            Self::Regression => 30,
        }
    }

    /// Seconds predicted for `job` from `prior`, the jobs finished before it was dispatched,
    /// oldest finish first.
    pub fn predict(self, job: &Sample, prior: &[&Sample]) -> Option<f64> {
        let agent = || -> Vec<&Sample> {
            prior
                .iter()
                .copied()
                .filter(|s| s.agent == job.agent)
                .collect()
        };
        let enough = |group: &[&Sample]| group.len() >= MIN_PRIOR;
        match self {
            Self::Current => {
                let group: Vec<_> = prior
                    .iter()
                    .filter(|s| s.agent == job.agent && s.role == job.role)
                    .copied()
                    .collect();
                enough(&group).then(|| median(&durations(recent(&group))))
            }
            Self::Global => enough(prior).then(|| median(&durations(prior))),
            Self::Agent => {
                let group = agent();
                enough(&group).then(|| median(&durations(&group)))
            }
            Self::AgentModelEffort => {
                let group = same_model_effort(job, prior);
                enough(&group).then(|| median(&durations(&group)))
            }
            Self::Regression => {
                let group = agent();
                if !enough(&group) {
                    return None;
                }
                let points: Vec<(f64, f64)> = group
                    .iter()
                    .map(|s| (chars_ln(s.task_chars), s.duration_s.ln()))
                    .collect();
                let (slope, intercept) = ols(&points)?;
                Some((intercept + slope * chars_ln(job.task_chars)).exp())
            }
            Self::Hierarchical(k) => crate::estimates::blend(
                &durations(prior),
                &durations(&agent()),
                &durations(&same_model_effort(job, prior)),
                f64::from(k),
            ),
            Self::LeaderAgentFactor => {
                let estimate = job.estimate_s?;
                Some(estimate * leader_factor(job, prior)?)
            }
            Self::Chosen => {
                if let Some(estimate) = job.estimate_s {
                    return Some(estimate * leader_factor(job, prior).unwrap_or(1.0));
                }
                Self::Hierarchical(3).predict(job, prior).or_else(|| {
                    let role: Vec<_> = prior
                        .iter()
                        .filter(|s| s.agent == job.agent && s.role == job.role)
                        .copied()
                        .collect();
                    crate::estimates::median(&durations(recent(&role)))
                })
            }
            Self::EwMedian => {
                let group = agent();
                if !enough(&group) {
                    return None;
                }
                let recent = recent(&group);
                let weighted: Vec<(f64, f64)> = recent
                    .iter()
                    .rev()
                    .enumerate()
                    .map(|(age, s)| (s.duration_s, EW_DECAY.powi(age as i32)))
                    .collect();
                Some(weighted_median(weighted))
            }
            Self::Category => {
                let mine = category(job);
                let same: Vec<&Sample> = prior
                    .iter()
                    .copied()
                    .filter(|s| category(s) == mine)
                    .collect();
                let same_agent: Vec<&Sample> = same
                    .iter()
                    .copied()
                    .filter(|s| s.agent == job.agent)
                    .collect();
                [same_agent.as_slice(), same.as_slice(), prior]
                    .into_iter()
                    .find(|group| enough(group))
                    .map(|group| median(&durations(group)))
            }
            Self::LeaderEstimate => job.estimate_s,
            Self::RoomiaBase => job.estimate_s.or_else(|| Self::Current.predict(job, prior)),
        }
    }
}

/// The agent's leader factor from its prior jobs with an estimate, as the estimator learns it.
fn leader_factor(job: &Sample, prior: &[&Sample]) -> Option<f64> {
    let ratios: Vec<f64> = prior
        .iter()
        .filter(|s| s.agent == job.agent)
        .filter_map(|s| s.estimate_s.map(|estimate| s.duration_s / estimate))
        .collect();
    crate::estimates::leader_factor(&ratios)
}

fn same_model_effort<'a>(job: &Sample, prior: &[&'a Sample]) -> Vec<&'a Sample> {
    prior
        .iter()
        .copied()
        .filter(|s| s.agent == job.agent && s.model == job.model && s.effort == job.effort)
        .collect()
}

fn recent<'a, 'b>(group: &'b [&'a Sample]) -> &'b [&'a Sample] {
    &group[group.len().saturating_sub(RECENT)..]
}

fn durations(group: &[&Sample]) -> Vec<f64> {
    group.iter().map(|s| s.duration_s).collect()
}

fn chars_ln(chars: usize) -> f64 {
    (chars.max(1) as f64).ln()
}

/// The median as `statusline::medians` takes it: the mean of the two middle values.
pub fn median(values: &[f64]) -> f64 {
    crate::estimates::median(values).unwrap_or(f64::NAN)
}

fn weighted_median(mut values: Vec<(f64, f64)>) -> f64 {
    values.sort_unstable_by(|a, b| a.0.total_cmp(&b.0));
    let half = values.iter().map(|v| v.1).sum::<f64>() / 2.0;
    let mut seen = 0.0;
    for (value, weight) in &values {
        seen += weight;
        if seen >= half {
            return *value;
        }
    }
    values.last().map_or(0.0, |v| v.0)
}

/// Slope and intercept, or `None` when x does not vary.
fn ols(points: &[(f64, f64)]) -> Option<(f64, f64)> {
    let n = points.len() as f64;
    let mx = points.iter().map(|p| p.0).sum::<f64>() / n;
    let my = points.iter().map(|p| p.1).sum::<f64>() / n;
    let sxx: f64 = points.iter().map(|p| (p.0 - mx).powi(2)).sum();
    if sxx < 1e-9 {
        return None;
    }
    let sxy: f64 = points.iter().map(|p| (p.0 - mx) * (p.1 - my)).sum();
    let slope = sxy / sxx;
    Some((slope, my - slope * mx))
}

/// Every algorithm's prediction for every sample, walk forward.
pub fn predictions(samples: &[Sample]) -> Vec<BTreeMap<Algo, f64>> {
    samples
        .iter()
        .map(|job| {
            let mut prior: Vec<&Sample> = samples
                .iter()
                .filter(|s| s.finished <= job.dispatched && s.id != job.id)
                .collect();
            prior.sort_by(|a, b| a.finished.cmp(&b.finished).then(a.id.cmp(&b.id)));
            ALGOS
                .iter()
                .filter_map(|algo| {
                    algo.predict(job, &prior)
                        .filter(|p| p.is_finite() && *p > 0.0)
                        .map(|p| (*algo, p))
                })
                .collect()
        })
        .collect()
}

/// Error summary for one algorithm: sample count, bias, spread and how often it was close.
#[derive(Clone, Debug, PartialEq)]
pub struct Stats {
    pub n: usize,
    pub mean: f64,
    pub sd: f64,
    pub mae: f64,
    pub p80: f64,
    pub within_2x: f64,
}

/// Summarises logged prediction errors, or `None` when there are none.
pub fn stats(errors: &[f64]) -> Option<Stats> {
    let n = errors.len();
    if n == 0 {
        return None;
    }
    let mean = errors.iter().sum::<f64>() / n as f64;
    let sd = if n > 1 {
        (errors.iter().map(|e| (e - mean).powi(2)).sum::<f64>() / (n - 1) as f64).sqrt()
    } else {
        0.0
    };
    let mut abs: Vec<f64> = errors.iter().map(|e| e.abs()).collect();
    abs.sort_unstable_by(f64::total_cmp);
    let mae = abs.iter().sum::<f64>() / n as f64;
    let rank = (n as f64 * 0.8).ceil() as usize;
    let p80 = abs[rank.clamp(1, n) - 1];
    let limit = 2f64.ln() + 1e-12;
    let within_2x = abs.iter().filter(|e| **e <= limit).count() as f64 / n as f64;
    Some(Stats {
        n,
        mean,
        sd,
        mae,
        p80,
        within_2x,
    })
}

/// Rows sorted by standard deviation, with ties within [`TIE`] broken by simplicity.
pub fn rank(mut rows: Vec<(Algo, Stats)>) -> Vec<(Algo, Stats)> {
    rows.sort_by(|a, b| a.1.sd.total_cmp(&b.1.sd));
    let mut out = Vec::with_capacity(rows.len());
    let mut start = 0;
    while start < rows.len() {
        let floor = rows[start].1.sd;
        let end = rows[start..]
            .iter()
            .position(|row| row.1.sd > floor + TIE)
            .map_or(rows.len(), |offset| start + offset);
        let mut tied = rows[start..end].to_vec();
        tied.sort_by_key(|row| row.0.simplicity());
        out.extend(tied);
        start = end;
    }
    out
}

fn errors(
    samples: &[Sample],
    preds: &[BTreeMap<Algo, f64>],
    algo: Algo,
    rows: &[usize],
) -> Vec<f64> {
    rows.iter()
        .filter_map(|&i| {
            preds[i]
                .get(&algo)
                .map(|p| (samples[i].duration_s / p).ln())
        })
        .collect()
}

fn common(preds: &[BTreeMap<Algo, f64>], algos: &[Algo], rows: &[usize]) -> Vec<usize> {
    rows.iter()
        .copied()
        .filter(|&i| algos.iter().all(|algo| preds[i].contains_key(algo)))
        .collect()
}

fn table(
    title: &str,
    samples: &[Sample],
    preds: &[BTreeMap<Algo, f64>],
    algos: &[Algo],
    rows: &[usize],
    total: usize,
) -> (String, Vec<Algo>) {
    let ranked = rank(
        algos
            .iter()
            .filter_map(|&algo| stats(&errors(samples, preds, algo, rows)).map(|s| (algo, s)))
            .collect(),
    );
    let mut out = format!("\n{title}\n");
    out.push_str(&format!(
        "{:<32} {:>5} {:>6} {:>7} {:>6} {:>6} {:>7} {:>8}\n",
        "algorithm", "n", "cover", "bias", "sd", "MAE", "p80|e|", "in 0.5-2x"
    ));
    for (algo, s) in &ranked {
        let covered = (0..samples.len())
            .filter(|&i| preds[i].contains_key(algo))
            .count();
        out.push_str(&format!(
            "{:<32} {:>5} {:>5.0}% {:>+7.2} {:>6.2} {:>6.2} {:>7.2} {:>7.0}%\n",
            algo.name(),
            s.n,
            100.0 * covered as f64 / total.max(1) as f64,
            s.mean,
            s.sd,
            s.mae,
            s.p80,
            100.0 * s.within_2x
        ));
    }
    (out, ranked.into_iter().map(|row| row.0).collect())
}

/// The whole report for a list of samples sorted by dispatch time.
pub fn report(samples: &[Sample], dropped: &BTreeMap<&'static str, usize>) -> String {
    let total = samples.len();
    let mut out = format!(
        "Kept {total} jobs that finished successfully with a real duration; dropped {}:\n",
        dropped.values().sum::<usize>()
    );
    for (reason, count) in dropped {
        out.push_str(&format!("  {count:>4}  {reason}\n"));
    }
    if total == 0 {
        return out;
    }
    out.push_str(&format!(
        "Error = ln(actual/predicted); a job is predicted only from jobs finished before it was \
         dispatched, and only when its group has at least {MIN_PRIOR} prior jobs.\n\
         cover = share of the {total} kept jobs the algorithm could predict.\n"
    ));
    let preds = predictions(samples);
    let all: Vec<usize> = (0..total).collect();
    let (text, ranking) = table(
        &format!(
            "Common subset: jobs every algorithm can predict ({} jobs)",
            common(&preds, &ALGOS, &all).len()
        ),
        samples,
        &preds,
        &ALGOS,
        &common(&preds, &ALGOS, &all),
        total,
    );
    out.push_str(&text);
    let history_only: Vec<Algo> = ALGOS
        .iter()
        .copied()
        .filter(|algo| !uses_estimate(*algo))
        .collect();
    let history_rows = common(&preds, &history_only, &all);
    let (text, history_ranking) = table(
        &format!(
            "Common subset without the leader's estimate ({} jobs)",
            history_rows.len()
        ),
        samples,
        &preds,
        &history_only,
        &history_rows,
        total,
    );
    out.push_str(&text);
    let (text, _) = table(
        "Own coverage: every job each algorithm can predict",
        samples,
        &preds,
        &ALGOS,
        &all,
        total,
    );
    out.push_str(&text);
    for (label, top) in [
        ("common subset", &ranking),
        (
            "common subset without the leader's estimate",
            &history_ranking,
        ),
    ] {
        let top: Vec<Algo> = top.iter().copied().take(3).collect();
        out.push_str(&format!(
            "\nPer agent, top 3 of the {label}: {}\n",
            top.iter().map(|a| a.name()).collect::<Vec<_>>().join(", ")
        ));
        let agents: Vec<&str> = {
            let mut seen = HashSet::new();
            let mut agents: Vec<&str> = samples
                .iter()
                .map(|s| s.agent.as_str())
                .filter(|a| seen.insert(*a))
                .collect();
            agents.sort_unstable();
            agents
        };
        for agent in agents {
            let rows: Vec<usize> = (0..total).filter(|&i| samples[i].agent == agent).collect();
            let rows = common(&preds, &top, &rows);
            if rows.is_empty() {
                continue;
            }
            let (text, _) = table(
                &format!("  {agent} ({} jobs all three predict)", rows.len()),
                samples,
                &preds,
                &top,
                &rows,
                total,
            );
            out.push_str(&text);
        }
    }
    out
}

/// Loads the room's finished jobs and returns the whole backtest report.
pub fn run(room: &Path) -> String {
    let (samples, dropped) = load(room);
    report(&samples, &dropped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const T0: i64 = 1_800_000_000;

    fn record(id: &str, agent: &str, start: i64, seconds: i64, status: &str) -> Value {
        let at = |offset: i64| {
            DateTime::from_timestamp_secs(T0 + offset)
                .unwrap()
                .to_rfc3339()
        };
        json!({
            "id": id, "agent": agent, "role": "junior", "model": "m", "effort": "medium",
            "task": "x".repeat(100), "estimate": 2.0, "status": status,
            "started": at(start), "finished": at(start + seconds), "error": null,
        })
    }

    /// Sequential jobs for agent `a` lasting 100, 200, 300, 400 s, then one for `b`.
    fn history() -> Vec<Sample> {
        let mut out = Vec::new();
        let mut start = 0;
        for (i, seconds) in [100, 200, 300, 400].into_iter().enumerate() {
            out.push(classify(&record(&format!("a{i}"), "a", start, seconds, "done")).unwrap());
            start += seconds + 10;
        }
        out.push(classify(&record("b0", "b", start, 50, "done")).unwrap());
        sort(&mut out);
        out
    }

    #[test]
    fn drops_unsuccessful_jobs_with_a_reason() {
        let mut blocked = record("x", "a", 0, 10, "blocked");
        assert_eq!(classify(&blocked).unwrap_err(), "blocked");
        blocked["error"] = json!("Check gate: git ls-files failed (signal: 9 (SIGKILL))");
        assert_eq!(classify(&blocked).unwrap_err(), "blocked: gate SIGKILLed");
        let mut delivered = record("x", "a", 0, 10, "blocked");
        delivered["partial_work"] = json!(true);
        assert_eq!(
            classify(&delivered).unwrap_err(),
            "blocked though work was delivered"
        );
        let mut cancelled = record("x", "a", 0, 10, "failed");
        cancelled["error"] = json!("cancelled");
        assert_eq!(classify(&cancelled).unwrap_err(), "cancelled");
        let mut quota = record("x", "a", 0, 10, "failed");
        quota["error"] = json!("Codex: You've hit your usage limit");
        assert_eq!(classify(&quota).unwrap_err(), "quota-limited");
        assert_eq!(
            classify(&record("x", "a", 0, 10, "limit_hit")).unwrap_err(),
            "quota-limited"
        );
        assert_eq!(
            classify(&record("x", "a", 0, 10, "timeout")).unwrap_err(),
            "timed out"
        );
        assert_eq!(
            classify(&record("x", "a", 0, 10, "failed")).unwrap_err(),
            "failed"
        );
        let mut open = record("x", "a", 0, 10, "done");
        open["finished"] = Value::Null;
        assert_eq!(classify(&open).unwrap_err(), "no finish time");
        assert_eq!(
            classify(&record("x", "a", 0, 0, "done")).unwrap_err(),
            "no real duration"
        );
        let done = classify(&record("x", "a", 0, 90, "done")).unwrap();
        assert_eq!((done.duration_s, done.estimate_s), (90.0, Some(120.0)));
    }

    #[test]
    fn merge_queue_time_moves_dispatch_back() {
        let mut merged = record("x", "a", 1000, 60, "done");
        merged["merge_seconds"] = json!(300.0);
        let sample = classify(&merged).unwrap();
        assert_eq!(sample.duration_s, 60.0);
        assert_eq!(sample.dispatched.timestamp(), T0 + 700);
    }

    #[test]
    fn load_counts_drops_and_skips_a_blocked_job() {
        let room = tempfile::tempdir().unwrap();
        let jobs = room.path().join("jobs");
        fs::create_dir(&jobs).unwrap();
        for (i, value) in [
            record("d1", "a", 0, 10, "done"),
            record("d2", "a", 20, 10, "done"),
            record("bl", "a", 40, 10, "blocked"),
        ]
        .iter()
        .enumerate()
        {
            fs::write(jobs.join(format!("{i}.json")), value.to_string()).unwrap();
        }
        fs::write(jobs.join("broken.json"), "{").unwrap();
        fs::write(jobs.join("d1.log"), "not a record").unwrap();
        let (samples, dropped) = load(room.path());
        assert_eq!(
            samples.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["d1", "d2"]
        );
        assert_eq!(dropped.get("blocked"), Some(&1));
        assert_eq!(dropped.get("unreadable record"), Some(&1));
        assert!(run(room.path()).contains("1  blocked"));
    }

    #[test]
    fn known_answers() {
        let samples = history();
        let preds = predictions(&samples);
        // a0..a2 have fewer than three prior jobs of their agent.
        for pred in &preds[..3] {
            assert!(!pred.contains_key(&Algo::Agent));
            assert!(!pred.contains_key(&Algo::Current));
        }
        // a3 sees 100, 200, 300.
        assert_eq!(preds[3][&Algo::Agent], 200.0);
        assert_eq!(preds[3][&Algo::Current], 200.0);
        assert_eq!(preds[3][&Algo::AgentModelEffort], 200.0);
        assert_eq!(preds[3][&Algo::Global], 200.0);
        // Newest weighs most: weights 0.64, 0.8, 1 on 100, 200, 300; half of 2.44 is 1.22,
        // reached at 200 (0.64 + 0.8).
        assert_eq!(preds[3][&Algo::EwMedian], 200.0);
        assert_eq!(preds[3][&Algo::LeaderEstimate], 120.0);
        assert_eq!(preds[3][&Algo::RoomiaBase], 120.0);
        // Same task length everywhere: no regression.
        assert!(!preds[3].contains_key(&Algo::Regression));
        // b0 sees a0..a3: global median of 100..400 is 250; b has no history, so the blend
        // stays global.
        assert_eq!(preds[4][&Algo::Global], 250.0);
        assert!((preds[4][&Algo::Hierarchical(5)] - 250.0).abs() < 1e-9);
        assert!(!preds[4].contains_key(&Algo::Agent));
    }

    #[test]
    fn leader_agent_factor_scales_the_estimate_once_the_agent_has_history() {
        let samples = history();
        let preds = predictions(&samples);
        // a0..a2 have fewer than three earlier jobs with an estimate: no factor, and the chosen
        // method keeps the bare estimate.
        for pred in &preds[..3] {
            assert!(!pred.contains_key(&Algo::LeaderAgentFactor));
            assert_eq!(pred[&Algo::Chosen], 120.0);
        }
        // a3 sees 100, 200, 300 s against 120 s estimates: factor 200/120, so 200 s.
        assert!((preds[3][&Algo::LeaderAgentFactor] - 200.0).abs() < 1e-9);
        assert!((preds[3][&Algo::Chosen] - 200.0).abs() < 1e-9);
        // b0 has an estimate but b has no history of its own.
        assert!(!preds[4].contains_key(&Algo::LeaderAgentFactor));
        assert_eq!(preds[4][&Algo::Chosen], 120.0);
        // Without an estimate the chosen method is the blend k=3.
        let mut bare = samples.clone();
        bare[4].estimate_s = None;
        let preds = predictions(&bare);
        assert_eq!(preds[4][&Algo::Chosen], preds[4][&Algo::Hierarchical(3)]);
    }

    #[test]
    fn hierarchical_shrinks_toward_the_parent() {
        let samples = history();
        let pred = predictions(&samples)[3][&Algo::Hierarchical(3)];
        // global = agent = agent+model+effort = 200 here, so any k gives 200.
        assert!((pred - 200.0).abs() < 1e-9);
        let job = &samples[3];
        let prior: Vec<&Sample> = samples[..3].iter().collect();
        let mut other = samples[2].clone();
        other.agent = "c".into();
        other.duration_s = 1000.0;
        let mixed: Vec<&Sample> = prior.iter().copied().chain([&other]).collect();
        // global median of 100,200,300,1000 = 250; agent a (n=3) median 200, weight 3/6.
        let expected = (0.5f64 * 200f64.ln() + 0.5 * 250f64.ln()).exp();
        let expected = (0.5 * 200f64.ln() + 0.5 * expected.ln()).exp();
        let got = Algo::Hierarchical(3).predict(job, &mixed).unwrap();
        assert!((got - expected).abs() < 1e-6, "{got} vs {expected}");
    }

    #[test]
    fn regression_recovers_a_power_law() {
        let mut samples = Vec::new();
        for (i, chars) in [100usize, 200, 400, 800].into_iter().enumerate() {
            let mut value = record(&format!("r{i}"), "a", i as i64 * 10_000, 1, "done");
            value["task"] = json!("x".repeat(chars));
            let mut sample = classify(&value).unwrap();
            // duration = 2 * chars
            sample.duration_s = 2.0 * chars as f64;
            sample.finished =
                sample.dispatched + chrono::Duration::seconds(sample.duration_s as i64);
            samples.push(sample);
        }
        let pred = predictions(&samples)[3][&Algo::Regression];
        assert!((pred - 1600.0).abs() < 1e-6, "{pred}");
    }

    #[test]
    fn walk_forward_never_uses_the_future() {
        let samples = history();
        let before = predictions(&samples);
        let mut more = samples.clone();
        // A huge job dispatched last must not change any earlier prediction.
        let mut late = samples[4].clone();
        late.id = "late".into();
        late.dispatched += chrono::Duration::seconds(1000);
        late.finished = late.dispatched + chrono::Duration::seconds(1_000_000);
        late.duration_s = 1_000_000.0;
        late.agent = "a".into();
        more.push(late);
        // A job running alongside a3 (finishes after a3 is dispatched) is not prior to it.
        let mut overlap = samples[3].clone();
        overlap.id = "overlap".into();
        overlap.dispatched -= chrono::Duration::seconds(5);
        overlap.finished = samples[3].dispatched + chrono::Duration::seconds(1);
        overlap.duration_s = 99_999.0;
        more.push(overlap);
        sort(&mut more);
        let after = predictions(&more);
        // Up to a3 nothing new had finished, so nothing may change. b0 is dispatched after the
        // overlapping job finished, so it may (and does) see it.
        let cutoff = samples[3].dispatched;
        let mut checked = 0;
        for (i, sample) in more.iter().enumerate() {
            if let Some(j) = samples.iter().position(|s| s.id == sample.id)
                && sample.dispatched <= cutoff
            {
                assert_eq!(after[i], before[j], "{}", sample.id);
                checked += 1;
            }
        }
        assert_eq!(checked, 4);
        let b0 = more.iter().position(|s| s.id == "b0").unwrap();
        assert_eq!(after[b0][&Algo::Global], 300.0);
    }

    /// A sample with the fields the category rule reads.
    fn sample(id: &str, agent: &str, title: &str, files: &[&str], task_chars: usize) -> Sample {
        let mut s = classify(&record(id, agent, 0, 100, "done")).unwrap();
        s.role = Some("junior".into());
        s.title = title.into();
        s.task_chars = task_chars;
        s.files = files.iter().map(|f| (*f).to_owned()).collect();
        s.files_total = s.files.len();
        s
    }

    #[test]
    fn category_rule_has_one_case_per_category() {
        let code = ["crates/a/src/x.rs", "crates/a/src/y.rs"];
        let many: Vec<String> = (0..LONG_CODE_FILES)
            .map(|i| format!("src/f{i}.rs"))
            .collect();
        let many: Vec<&str> = many.iter().map(String::as_str).collect();

        let mut review = sample("r", "a", "add x", &code, 500);
        review.read_only = true;
        assert_eq!(category(&review), Category::Review);
        let mut intern = sample("r", "a", "add x", &code, 500);
        intern.role = Some("intern".into());
        assert_eq!(category(&intern), Category::Review);
        let mut kind = sample("r", "a", "add x", &[], 500);
        kind.kind = Some("review".into());
        assert_eq!(category(&kind), Category::Review);

        assert_eq!(
            category(&sample("p", "a", "fix x", &[], 500)),
            Category::Report
        );
        assert_eq!(
            category(&sample(
                "v",
                "a",
                "add note",
                &["vault/n.md", "docs/a.md"],
                500
            )),
            Category::Vault
        );
        // Mixed paths are not vault content.
        assert_ne!(
            category(&sample(
                "v",
                "a",
                "add note",
                &["vault/n.md", "src/a.rs"],
                500
            )),
            Category::Vault
        );
        assert_eq!(
            category(&sample("t", "a", "Debug the flaky gate", &code, 500)),
            Category::TestDebug
        );
        assert_eq!(
            category(&sample("s", "a", "rename x", &code[..1], 500)),
            Category::SmallFix
        );
        assert_eq!(
            category(&sample("n", "a", "add x", &code, SMALL_FIX_TASK_CHARS + 1)),
            Category::ShortNewCode
        );
        assert_eq!(
            category(&sample("l", "a", "add x", &many, 500)),
            Category::LongNewCode
        );
        assert_eq!(
            category(&sample("l", "a", "add x", &code, LONG_CODE_TASK_CHARS)),
            Category::LongNewCode
        );
        // A read-only job whose title says fix stays a review.
        let mut fixish = sample("f", "a", "fix x", &code, 500);
        fixish.read_only = true;
        assert_eq!(category(&fixish), Category::Review);
    }

    #[test]
    fn changes_text_gives_paths_and_count() {
        assert_eq!(parse_changes(""), (vec![], 0));
        assert_eq!(
            parse_changes("a.rs, b.rs"),
            (vec!["a.rs".into(), "b.rs".into()], 2)
        );
        let (files, total) = parse_changes("9 paths: a, b and 7 more (see `git -C /w status`)");
        assert_eq!((files, total), (vec!["a".into(), "b".into()], 9));
    }

    /// Prior jobs for the category method: `(id, agent, category-deciding files, seconds)`.
    fn cat_job(id: &str, agent: &str, vault: bool, seconds: f64, at: i64) -> Sample {
        let files: &[&str] = if vault {
            &["vault/n.md"]
        } else {
            &["src/a.rs"]
        };
        let mut s = sample(id, agent, "add x", files, 500);
        s.duration_s = seconds;
        s.dispatched = DateTime::from_timestamp_secs(T0 + at).unwrap();
        s.finished = s.dispatched + chrono::Duration::seconds(seconds as i64);
        s
    }

    #[test]
    fn category_median_falls_back_and_never_sees_later_jobs() {
        let mut jobs = Vec::new();
        // Vault jobs of agent a: 10, 20, 30; of agent b: 1000 (too few of its own).
        for (i, s) in [10.0, 20.0, 30.0].into_iter().enumerate() {
            jobs.push(cat_job(&format!("va{i}"), "a", true, s, i as i64 * 100));
        }
        jobs.push(cat_job("vb", "b", true, 1000.0, 310));
        // Code jobs of agent a: 500, 600, 700.
        for (i, s) in [500.0, 600.0, 700.0].into_iter().enumerate() {
            jobs.push(cat_job(
                &format!("ca{i}"),
                "a",
                false,
                s,
                1000 + i as i64 * 1000,
            ));
        }
        sort(&mut jobs);
        let at = |id: &str| jobs.iter().position(|s| s.id == id).unwrap();
        let prior_of = |job: &Sample| -> Vec<&Sample> {
            jobs.iter()
                .filter(|s| s.finished <= job.dispatched)
                .collect()
        };

        // Same category and agent: median of 10, 20, 30.
        let mut next = cat_job("n1", "a", true, 1.0, 10_000);
        assert_eq!(Algo::Category.predict(&next, &prior_of(&next)), Some(20.0));
        // Agent c has no vault jobs: the category alone, 10, 20, 30, 1000 -> 25.
        next.agent = "c".into();
        assert_eq!(Algo::Category.predict(&next, &prior_of(&next)), Some(25.0));
        // A category nobody has: the overall median of all seven priors, 500.
        let mut review = cat_job("n2", "a", false, 1.0, 10_000);
        review.read_only = true;
        assert_eq!(
            Algo::Category.predict(&review, &prior_of(&review)),
            Some(500.0)
        );

        // No leakage: a job in the middle sees only what finished before it was dispatched,
        // and a later job with a huge duration changes nothing.
        let before = predictions(&jobs);
        let mut more = jobs.clone();
        let mut late = cat_job("late", "a", true, 9_000_000.0, 100_000);
        late.finished = late.dispatched + chrono::Duration::seconds(9_000_000);
        more.push(late);
        sort(&mut more);
        let after = predictions(&more);
        for (j, job) in jobs.iter().enumerate() {
            let i = more.iter().position(|s| s.id == job.id).unwrap();
            assert_eq!(
                after[i].get(&Algo::Category),
                before[j].get(&Algo::Category)
            );
        }
        // The third vault job sees only the first two: too few, so no prediction.
        assert!(!before[at("va2")].contains_key(&Algo::Category));
    }

    #[test]
    fn ties_are_broken_by_simplicity_and_stats_are_right() {
        let s = |sd: f64| Stats {
            n: 1,
            mean: 0.0,
            sd,
            mae: 0.0,
            p80: 0.0,
            within_2x: 1.0,
        };
        let ranked = rank(vec![
            (Algo::Regression, s(0.50)),
            (Algo::Global, s(0.515)),
            (Algo::Agent, s(0.40)),
        ]);
        let order: Vec<Algo> = ranked.iter().map(|r| r.0).collect();
        assert_eq!(order, [Algo::Agent, Algo::Global, Algo::Regression]);
        let stats = stats(&[0.0, 2f64.ln(), -1.0, 1.0]).unwrap();
        assert_eq!(stats.n, 4);
        assert!((stats.within_2x - 0.5).abs() < 1e-12);
        assert_eq!(stats.p80, 1.0);
    }
}
