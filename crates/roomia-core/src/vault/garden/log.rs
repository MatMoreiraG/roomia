use super::*;

// ---------------------------------------------------------------------------------------------
// Log and daily budget
// ---------------------------------------------------------------------------------------------

/// One garden job, a line of `vault-garden.jsonl`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GardenRun {
    /// RFC 3339 time the run ended.
    pub at: String,
    /// Local `YYYY-MM-DD`, the day the tokens count against.
    pub date: String,
    pub batch: String,
    /// 1 for the first call, 2 for the retry on another agent.
    pub attempt: u32,
    pub agent: String,
    pub account: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub job: Option<String>,
    /// Input plus output tokens the call reported (the estimate when it reported none).
    pub tokens: u64,
    pub notes: Vec<String>,
    pub filed: Vec<String>,
    pub rejected: Vec<Rejection>,
    pub removed: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Appends `run` to the garden log in `room`.
pub fn record_run(room: &Path, run: &GardenRun) -> Result<()> {
    let mut line = serde_json::to_string(run)?;
    line.push('\n');
    let path = room.join(LOG_FILE);
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .with_context(|| format!("could not open {}", path.display()))?;
    file.write_all(line.as_bytes())?;
    Ok(())
}

/// Every run in the garden log of `room`; unreadable lines are skipped.
pub fn runs(room: &Path) -> Vec<GardenRun> {
    fs::read_to_string(room.join(LOG_FILE))
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect()
}

/// Tokens garden runs spent on `date` (`YYYY-MM-DD`).
pub fn spent_on(room: &Path, date: &str) -> u64 {
    runs(room)
        .iter()
        .filter(|run| run.date == date)
        .map(|run| run.tokens)
        .sum()
}
