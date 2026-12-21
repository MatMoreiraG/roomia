//! Per-job vault pointer and draft metrics in `<room>/vault-metrics.jsonl`, and `roomia vault
//! stats`.

use std::{
    fmt::Write as _,
    fs::{self, OpenOptions},
    io::{self, Write as _},
    path::Path,
};

use anyhow::Result;
use chrono::{DateTime, FixedOffset};
use serde::{Deserialize, Serialize};

const LOOKUP_EVENT: &str = "vault_lookup";
pub const METRICS_FILE: &str = "vault-metrics.jsonl";
/// One line per review of a gardened note, in the room folder.
pub const REVIEWS_FILE: &str = "vault-reviews.jsonl";
/// A model whose average review score is below this is suggested for removal from
/// `routes = ["vault"]`.
pub const MODEL_SCORE_FLOOR: f64 = 6.0;
/// Threshold above which stale pointer share triggers a warning (30%).
pub const STALE_THRESHOLD_PCT: usize = 30;
/// Threshold above which job miss rate triggers a warning (10%).
pub const MISS_THRESHOLD_PCT: usize = 10;

/// One line in `<room>/vault-metrics.jsonl`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct JobMetric {
    pub job: String,
    pub at: DateTime<FixedOffset>,
    pub lines: usize,
    pub tokens: usize,
    pub stale: usize,
    pub stale_share: f64,
    #[serde(default)]
    pub shown: Vec<String>,
    pub misses: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_filled: Option<bool>,
    pub struggle: bool,
}

/// One line in `<room>/vault-reviews.jsonl`: a reviewer's score for a note and who wrote it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReviewRecord {
    pub note: String,
    /// The account that wrote the reviewed prose.
    pub author: String,
    /// The model that wrote it; empty when unknown.
    #[serde(default)]
    pub model: String,
    /// Mean of correct, clear and complete (0-10).
    pub score: f64,
    #[serde(default)]
    pub sentence: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<DateTime<FixedOffset>>,
    /// Tokens the review call reported (or its estimate); 0 when not recorded.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub tokens: u64,
}

fn is_zero(value: &u64) -> bool {
    *value == 0
}

/// Every review in `<room>/vault-reviews.jsonl`, in file order; unreadable lines are skipped.
pub fn reviews(room: &Path) -> Vec<ReviewRecord> {
    fs::read_to_string(room.join(REVIEWS_FILE))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line.trim()).ok())
        .collect()
}

/// Appends one review to `<room>/vault-reviews.jsonl`.
pub fn record_review(room: &Path, review: &ReviewRecord) -> Result<()> {
    let mut line = serde_json::to_string(review)?;
    line.push('\n');
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(room.join(REVIEWS_FILE))?;
    file.write_all(line.as_bytes())?;
    Ok(())
}

/// Average review score per model, as `(model, reviews, average)` sorted by model name. A
/// missing file gives no rows; reviews with no model group as `unknown`.
pub fn model_scores(room: &Path) -> Result<Vec<(String, usize, f64)>> {
    let text = match fs::read_to_string(room.join(REVIEWS_FILE)) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut sums: std::collections::BTreeMap<String, (usize, f64)> = Default::default();
    for line in text.lines().map(str::trim).filter(|line| !line.is_empty()) {
        let review: ReviewRecord = serde_json::from_str(line)?;
        let model = if review.model.is_empty() {
            "unknown".to_owned()
        } else {
            review.model
        };
        let row = sums.entry(model).or_default();
        row.0 += 1;
        row.1 += review.score;
    }
    Ok(sums
        .into_iter()
        .map(|(model, (count, sum))| (model, count, sum / count as f64))
        .collect())
}

/// Aggregated metrics across all recorded jobs in a room.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct VaultStats {
    pub jobs: usize,
    pub lines: usize,
    pub tokens: usize,
    pub stale: usize,
    pub misses: usize,
    pub jobs_with_misses: usize,
    pub drafts_filled: usize,
    pub drafts_empty: usize,
    pub no_draft: usize,
    pub struggle_jobs: usize,
    pub struggle_empty_drafts: usize,
    /// Lookups per job, in first-seen order, as `(job, lookups, hits)`.
    pub lookups: Vec<(String, usize, usize)>,
    /// Jobs with a metric line and no lookup.
    pub jobs_without_lookups: Vec<String>,
    /// Review scores per model, as `(model, reviews, average)`.
    pub model_scores: Vec<(String, usize, f64)>,
}

impl VaultStats {
    pub fn stale_share(&self) -> f64 {
        if self.lines == 0 {
            0.0
        } else {
            self.stale as f64 / self.lines as f64
        }
    }

    pub fn miss_rate(&self) -> f64 {
        if self.jobs == 0 {
            0.0
        } else {
            self.jobs_with_misses as f64 / self.jobs as f64
        }
    }

    pub fn stale_above_threshold(&self) -> bool {
        self.lines > 0 && self.stale * 100 > self.lines * STALE_THRESHOLD_PCT
    }

    pub fn misses_above_threshold(&self) -> bool {
        self.jobs > 0 && self.jobs_with_misses * 100 > self.jobs * MISS_THRESHOLD_PCT
    }

    pub fn struggle_empty_above_threshold(&self) -> bool {
        self.struggle_jobs > 0 && self.struggle_empty_drafts * 2 > self.struggle_jobs
    }
}

/// One lookup (`vault find` or `vault notes`) made inside a job, as a line in the metrics file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LookupEvent {
    pub event: String,
    pub job: String,
    pub term: String,
    pub hit: bool,
    pub at: DateTime<FixedOffset>,
}

/// Logs `{job, term, hit}` for a lookup a job made.
pub fn record_lookup(room: &Path, job: &str, term: &str, hit: bool) -> Result<()> {
    append_record(
        room,
        &LookupEvent {
            event: LOOKUP_EVENT.to_owned(),
            job: job.to_owned(),
            term: term.to_owned(),
            hit,
            at: chrono::Local::now().fixed_offset(),
        },
    )
}

/// Appends one metric record to `<room>/vault-metrics.jsonl`.
pub fn append_metric(room: &Path, metric: &JobMetric) -> Result<()> {
    append_record(room, metric)
}

pub(super) fn append_record(room: &Path, record: &impl Serialize) -> Result<()> {
    let path = room.join(METRICS_FILE);
    let mut line = serde_json::to_string(record)?;
    line.push('\n');
    crate::room::writes::append(&path, line.as_bytes(), || {
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        Ok(file.write_all(line.as_bytes())?)
    })
}

/// Reads `<room>/vault-metrics.jsonl` and aggregates totals. Missing file returns empty stats.
pub fn load_stats(room: &Path) -> Result<VaultStats> {
    let path = room.join(METRICS_FILE);
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(VaultStats {
                model_scores: model_scores(room)?,
                ..VaultStats::default()
            });
        }
        Err(error) => return Err(error.into()),
    };
    let mut stats = VaultStats::default();
    let mut jobs = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let record: serde_json::Value = serde_json::from_str(trimmed)?;
        if record["event"] == "vault_edit_quarantined" {
            continue;
        }
        if record["event"] == LOOKUP_EVENT {
            let lookup: LookupEvent = serde_json::from_value(record)?;
            let hit = usize::from(lookup.hit);
            match stats.lookups.iter_mut().find(|row| row.0 == lookup.job) {
                Some(row) => {
                    row.1 += 1;
                    row.2 += hit;
                }
                None => stats.lookups.push((lookup.job, 1, hit)),
            }
            continue;
        }
        let metric: JobMetric = serde_json::from_value(record)?;
        jobs.push(metric.job.clone());
        stats.jobs += 1;
        stats.lines = stats.lines.saturating_add(metric.lines);
        stats.tokens = stats.tokens.saturating_add(metric.tokens);
        stats.stale += metric.stale;
        stats.misses += metric.misses;
        if metric.misses > 0 {
            stats.jobs_with_misses += 1;
        }
        match metric.draft_filled {
            Some(true) => stats.drafts_filled += 1,
            Some(false) => stats.drafts_empty += 1,
            None => stats.no_draft += 1,
        }
        if metric.struggle {
            stats.struggle_jobs += 1;
            if metric.draft_filled == Some(false) {
                stats.struggle_empty_drafts += 1;
            }
        }
    }
    stats.model_scores = model_scores(room)?;
    stats.jobs_without_lookups = jobs
        .into_iter()
        .filter(|job| !stats.lookups.iter().any(|row| &row.0 == job))
        .collect();
    Ok(stats)
}

/// Formats `stats` for `roomia vault stats`.
pub fn format_stats(stats: &VaultStats) -> String {
    if stats.jobs == 0 && stats.lookups.is_empty() && stats.model_scores.is_empty() {
        return "No vault metrics recorded yet.\n".to_owned();
    }
    let jobs = stats.jobs.max(1) as f64;
    let avg_lines = stats.lines as f64 / jobs;
    let avg_tokens = stats.tokens as f64 / jobs;
    let stale_pct = stats.stale_share() * 100.0;
    let miss_pct = stats.miss_rate() * 100.0;

    let mut out = String::new();
    let _ = writeln!(out, "Vault metrics ({} jobs):", stats.jobs);
    let _ = writeln!(
        out,
        "  Pointers: {} lines, {} tokens (avg {:.1} lines, {:.1} tokens/job)",
        stats.lines, stats.tokens, avg_lines, avg_tokens
    );
    let _ = writeln!(
        out,
        "  Stale pointers: {}/{} ({:.1}%)",
        stats.stale, stats.lines, stale_pct
    );
    let _ = writeln!(
        out,
        "  Misses: {} across {}/{} jobs ({:.1}% of jobs)",
        stats.misses, stats.jobs_with_misses, stats.jobs, miss_pct
    );
    let _ = writeln!(
        out,
        "  Drafts: {} filled, {} empty ({} no-draft)",
        stats.drafts_filled, stats.drafts_empty, stats.no_draft
    );
    let _ = writeln!(
        out,
        "  Struggling jobs: {} ({} empty drafts)",
        stats.struggle_jobs, stats.struggle_empty_drafts
    );
    let _ = writeln!(out, "  Lookups per job:");
    for (job, count, hits) in &stats.lookups {
        let _ = writeln!(out, "    {job}: {count} ({hits} hit)");
    }
    if stats.lookups.is_empty() {
        let _ = writeln!(out, "    none");
    }
    if !stats.jobs_without_lookups.is_empty() {
        let _ = writeln!(
            out,
            "  Jobs with no lookups: {} ({})",
            stats.jobs_without_lookups.len(),
            stats.jobs_without_lookups.join(", ")
        );
    }
    let _ = writeln!(out, "  Review scores per model:");
    for (model, count, average) in &stats.model_scores {
        let _ = writeln!(out, "    {model}: {average:.1} ({count} reviews)");
    }
    if stats.model_scores.is_empty() {
        let _ = writeln!(out, "    none");
    }
    let _ = writeln!(out, "Thresholds:");
    for (model, _, average) in &stats.model_scores {
        if *average < MODEL_SCORE_FLOOR {
            let _ = writeln!(
                out,
                "  {model} averages {average:.1} (below {MODEL_SCORE_FLOOR}): consider removing it from routes = [\"vault\"]"
            );
        }
    }
    if stats.misses_above_threshold() {
        let _ = writeln!(
            out,
            "  misses above {MISS_THRESHOLD_PCT}% ({miss_pct:.1}%): build an edit-time pointer hook"
        );
    } else {
        let _ = writeln!(out, "  misses <= {MISS_THRESHOLD_PCT}% (ok)");
    }
    if stats.stale_above_threshold() {
        let _ = writeln!(
            out,
            "  stale above {STALE_THRESHOLD_PCT}% ({stale_pct:.1}%): add needles or confirm hot notes"
        );
    } else {
        let _ = writeln!(out, "  stale <= {STALE_THRESHOLD_PCT}% (ok)");
    }
    if stats.struggle_empty_above_threshold() {
        let _ = writeln!(
            out,
            "  struggling empty drafts above 50% ({}/{}): review those jobs",
            stats.struggle_empty_drafts, stats.struggle_jobs
        );
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const REVIEWS: &str = include_str!("fixtures/reviews.jsonl");

    #[test]
    fn reviews_average_per_model() {
        let room = tempfile::tempdir().unwrap();
        fs::write(room.path().join(REVIEWS_FILE), REVIEWS).unwrap();
        let rows = model_scores(room.path()).unwrap();
        assert_eq!(
            rows,
            vec![("haiku".to_owned(), 1, 4.0), ("sonnet".to_owned(), 2, 8.0)]
        );
        let text = format_stats(&load_stats(room.path()).unwrap());
        assert!(text.contains("sonnet: 8.0 (2 reviews)"), "{text}");
        assert!(text.contains("haiku averages 4.0"), "{text}");
    }

    #[test]
    fn lookups_are_counted_per_job_and_jobs_without_any_are_listed() {
        let room = tempfile::tempdir().unwrap();
        record_lookup(room.path(), "j1", "alpha", true).unwrap();
        record_lookup(room.path(), "j1", "beta", false).unwrap();
        let rows = fs::read_to_string(room.path().join(METRICS_FILE)).unwrap();
        assert_eq!(rows.lines().count(), 2, "{rows}");
        append_metric(
            room.path(),
            &JobMetric {
                job: "j2".into(),
                at: chrono::Utc::now().fixed_offset(),
                lines: 0,
                tokens: 0,
                stale: 0,
                stale_share: 0.0,
                shown: Vec::new(),
                misses: 0,
                draft_filled: None,
                struggle: false,
            },
        )
        .unwrap();
        let stats = load_stats(room.path()).unwrap();
        assert_eq!(stats.lookups, vec![("j1".to_owned(), 2, 1)]);
        assert_eq!(stats.jobs_without_lookups, vec!["j2".to_owned()]);
        let text = format_stats(&stats);
        assert!(text.contains("j1: 2 (1 hit)"), "{text}");
        assert!(text.contains("Jobs with no lookups: 1 (j2)"), "{text}");
    }
}
