//! How each agent CLI is started, and reading token counts from its output.

use crate::record::Tokens;
use serde_json::Value;
use std::path::Path;

/// The agent CLIs the runner knows how to start.
pub const BUILTIN: &[&str] = &["claude", "codex", "opencode", "agy"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Agent {
    /// A known CLI, started headless with its existing login.
    Builtin { name: String, model: Option<String> },
    /// Any command; the prompt is appended as its last argument.
    Custom { label: String, argv: Vec<String> },
}

impl Agent {
    pub fn builtin(name: &str, model: Option<String>) -> Result<Agent, String> {
        if !BUILTIN.contains(&name) {
            return Err(format!(
                "unknown agent {name:?}; known: {}",
                BUILTIN.join(", ")
            ));
        }
        Ok(Agent::Builtin {
            name: name.to_string(),
            model,
        })
    }

    pub fn label(&self) -> &str {
        match self {
            Agent::Builtin { name, .. } => name,
            Agent::Custom { label, .. } => label,
        }
    }

    pub fn model(&self) -> Option<&str> {
        match self {
            Agent::Builtin { model, .. } => model.as_deref(),
            Agent::Custom { .. } => None,
        }
    }

    pub fn argv(&self, prompt: &str) -> Vec<String> {
        let owned = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        match self {
            Agent::Custom { argv, .. } => {
                let mut argv = argv.clone();
                argv.push(prompt.to_string());
                argv
            }
            Agent::Builtin { name, model } => {
                let mut argv = match name.as_str() {
                    "claude" => owned(&[
                        "claude",
                        "-p",
                        prompt,
                        "--output-format",
                        "stream-json",
                        "--verbose",
                        "--permission-mode",
                        "acceptEdits",
                        "--allowedTools",
                        "Bash Read Edit Write Glob Grep",
                    ]),
                    "codex" => owned(&[
                        "codex",
                        "exec",
                        "--skip-git-repo-check",
                        "--sandbox",
                        "workspace-write",
                        "--json",
                    ]),
                    "agy" => owned(&["agy", "-p", prompt, "--output-format", "json"]),
                    _ => owned(&["opencode", "run"]),
                };
                if let Some(model) = model {
                    let flag = if matches!(name.as_str(), "codex" | "opencode") {
                        "-m"
                    } else {
                        "--model"
                    };
                    argv.extend(owned(&[flag, model]));
                }
                if matches!(name.as_str(), "codex" | "opencode") {
                    // Positional prompt last; `--` keeps a prompt starting with `-` intact.
                    argv.extend(owned(&["--", prompt]));
                }
                argv
            }
        }
    }

    /// Environment changes for an agent working in `work`.
    ///
    /// `PWD` is pinned because some CLIs take the project from it rather
    /// than the process directory. Variables that would tell an agent it is
    /// nested in another session or a Roomia job are removed.
    pub fn env(&self, work: &Path) -> (Vec<(String, String)>, Vec<String>) {
        let set = vec![
            ("PWD".to_string(), work.display().to_string()),
            (
                "CARGO_TARGET_DIR".to_string(),
                work.join("target").display().to_string(),
            ),
        ];
        let remove = std::env::vars_os()
            .filter_map(|(key, _)| key.into_string().ok())
            .filter(|key| {
                key == "CLAUDECODE" || key.starts_with("CLAUDE_CODE_") || key.starts_with("ROOMIA_")
            })
            .collect();
        (set, remove)
    }
}

/// JSON objects in `output`: the whole text as one value or array, or one
/// object per line.
fn events(output: &str) -> Vec<Value> {
    match serde_json::from_str::<Value>(output) {
        Ok(Value::Array(items)) => items.into_iter().filter(Value::is_object).collect(),
        Ok(value @ Value::Object(_)) => vec![value],
        _ => output
            .lines()
            .filter_map(|line| serde_json::from_str::<Value>(line.trim()).ok())
            .filter(Value::is_object)
            .collect(),
    }
}

fn number(value: &Value, path: &[&str]) -> Option<u64> {
    path.iter().try_fold(value, |v, key| v.get(key))?.as_u64()
}

/// Sums token counts reported in an agent's JSON output. Counts the agent
/// does not report stay `None`.
pub fn tokens(agent: &str, output: &str) -> Tokens {
    let mut total = Tokens::default();
    let mut add = |slot: fn(&mut Tokens) -> &mut Option<u64>, count: Option<u64>| {
        if let Some(count) = count {
            let slot = slot(&mut total);
            *slot = Some(slot.unwrap_or(0) + count);
        }
    };
    for event in events(output) {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        match (agent, kind) {
            ("claude", "result") => {
                let usage = &event["usage"];
                let fresh = number(usage, &["input_tokens"]);
                let read = number(usage, &["cache_read_input_tokens"]);
                let written = number(usage, &["cache_creation_input_tokens"]);
                let input = fresh.map(|f| f + read.unwrap_or(0) + written.unwrap_or(0));
                add(|t| &mut t.input, input);
                add(|t| &mut t.cached, read);
                add(|t| &mut t.output, number(usage, &["output_tokens"]));
            }
            ("codex", "turn.completed") => {
                let usage = &event["usage"];
                add(|t| &mut t.input, number(usage, &["input_tokens"]));
                add(|t| &mut t.cached, number(usage, &["cached_input_tokens"]));
                add(|t| &mut t.output, number(usage, &["output_tokens"]));
            }
            ("opencode", "step_finish") => {
                let usage = &event["part"]["tokens"];
                add(|t| &mut t.input, number(usage, &["input"]));
                add(|t| &mut t.cached, number(usage, &["cache", "read"]));
                add(|t| &mut t.output, number(usage, &["output"]));
            }
            ("agy", _) => {
                let usage = event
                    .get("usage")
                    .or_else(|| event.get("stats"))
                    .unwrap_or(&Value::Null);
                add(|t| &mut t.input, number(usage, &["input_tokens"]));
                add(|t| &mut t.cached, number(usage, &["cached_input_tokens"]));
                add(|t| &mut t.output, number(usage, &["output_tokens"]));
            }
            _ => {}
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_counts_cached_input_as_input() {
        let output = concat!(
            "{\"type\":\"system\"}\n",
            "{\"type\":\"result\",\"usage\":{\"input_tokens\":10,\"cache_read_input_tokens\":200,",
            "\"cache_creation_input_tokens\":5,\"output_tokens\":40}}\n"
        );
        let tokens = tokens("claude", output);
        assert_eq!(
            tokens,
            Tokens {
                input: Some(215),
                cached: Some(200),
                output: Some(40)
            }
        );
    }

    #[test]
    fn codex_sums_turns() {
        let line = "{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":100,\"cached_input_tokens\":60,\"output_tokens\":7}}";
        let tokens = tokens("codex", &format!("{line}\nnot json\n{line}\n"));
        assert_eq!(
            tokens,
            Tokens {
                input: Some(200),
                cached: Some(120),
                output: Some(14)
            }
        );
    }

    #[test]
    fn missing_counts_stay_unknown() {
        assert_eq!(tokens("custom", "{\"type\":\"result\"}"), Tokens::default());
        assert_eq!(tokens("claude", "plain text"), Tokens::default());
    }

    #[test]
    fn prompt_goes_last_for_positional_clis() {
        let codex = Agent::builtin("codex", Some("m1".into())).unwrap();
        let argv = codex.argv("-fix it");
        assert_eq!(&argv[argv.len() - 4..], ["-m", "m1", "--", "-fix it"]);
        let claude = Agent::builtin("claude", None).unwrap();
        assert_eq!(claude.argv("do")[..3], ["claude", "-p", "do"]);
        assert!(Agent::builtin("nope", None).is_err());
    }
}
