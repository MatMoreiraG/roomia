//! One line of `results.jsonl`: one agent on one task.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tokens {
    /// Input tokens, including cached ones.
    pub input: Option<u64>,
    pub cached: Option<u64>,
    pub output: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// Seconds since the Unix epoch when the run started.
    pub started_unix: u64,
    pub agent: String,
    pub model: Option<String>,
    pub task: String,
    pub kind: String,
    pub pass: bool,
    pub score: f64,
    pub agent_seconds: f64,
    /// Why the agent process did not exit 0, if it did not.
    pub agent_error: Option<String>,
    /// The agent changed the task directory it was never given.
    pub tampered: bool,
    pub check_seconds: f64,
    pub tests_passed: u64,
    pub tests_failed: u64,
    pub notes: String,
    pub tokens: Tokens,
    /// Where the agent and check logs were written.
    pub logs: String,
}
