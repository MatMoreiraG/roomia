//! Expected shell commands of a senior call (#247).
//!
//! A senior call declares the shell commands it expects to run (`expected_shell`, prefix
//! patterns such as `cargo fmt*`) or says it is an open investigation (`shell_free`, a one-line
//! reason). A senior call that declares neither runs as junior when the agent accepts junior.
//! Where an adapter sees the shell commands the agent ran, the commands that match no pattern
//! are recorded on the job as `shell_deviations`. Nothing is ever stopped, refused or warned
//! during the job; an adapter that cannot see commands records nothing.

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

/// At most this many deviating commands are kept; the count goes on.
pub const MAX_DEVIATIONS: usize = 20;
/// A kept command is cut to this many characters.
pub const MAX_COMMAND_CHARS: usize = 200;
const MAX_PATTERNS: usize = 50;
const MAX_PATTERN_CHARS: usize = 200;
const MAX_REASON_CHARS: usize = 300;

/// What a call declared about its shell use, as the job keeps it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ShellDeclaration {
    pub expected_shell: Vec<String>,
    pub shell_free: Option<String>,
    /// Why a senior call without a list runs as junior.
    pub role_downgraded: Option<String>,
    /// A senior call without a list on an agent that cannot run as junior.
    pub shell_undeclared: Option<String>,
}

impl ShellDeclaration {
    /// Whether the call declared its shell use: a list or a `shell_free` reason.
    pub fn declared(&self) -> bool {
        !self.expected_shell.is_empty() || self.shell_free.is_some()
    }
}

/// Shell commands the agent ran that match none of the call's patterns.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
pub struct ShellDeviations {
    pub count: usize,
    pub commands: Vec<String>,
}

impl ShellDeviations {
    fn add(&mut self, command: &str) {
        self.count += 1;
        if self.commands.len() < MAX_DEVIATIONS {
            self.commands
                .push(command.trim().chars().take(MAX_COMMAND_CHARS).collect());
        }
    }

    /// Adds the deviations of `other`, keeping the first [`MAX_DEVIATIONS`] commands.
    pub fn merge(&mut self, other: Self) {
        let extra = other.count.saturating_sub(other.commands.len());
        for command in other.commands {
            self.add(&command);
        }
        self.count += extra;
    }
}

/// Checks and trims the patterns a call passed. An empty list is no list.
pub fn clean_patterns(patterns: &[String]) -> Result<Vec<String>> {
    let patterns: Vec<String> = patterns
        .iter()
        .map(|pattern| pattern.trim().to_owned())
        .collect();
    ensure!(
        patterns.len() <= MAX_PATTERNS,
        "expected_shell takes at most {MAX_PATTERNS} patterns"
    );
    for pattern in &patterns {
        ensure!(
            !pattern.is_empty() && pattern != "*",
            "expected_shell patterns must name a command, such as \"cargo fmt*\""
        );
        ensure!(
            !pattern.contains(['\n', '\r']) && pattern.chars().count() <= MAX_PATTERN_CHARS,
            "each expected_shell pattern is one line of at most {MAX_PATTERN_CHARS} characters"
        );
    }
    Ok(patterns)
}

/// Checks a `shell_free` reason: one non-empty line, cut to 300 characters.
pub fn clean_reason(reason: &str) -> Result<String> {
    let reason = reason.trim();
    ensure!(
        !reason.is_empty() && !reason.contains(['\n', '\r']),
        "shell_free takes a one-line reason, such as \"open investigation of the flaky test\""
    );
    Ok(reason.chars().take(MAX_REASON_CHARS).collect())
}

/// Whether one command matches one pattern: a trailing `*` is a prefix match, anything else
/// must match the whole command. Both sides are compared with runs of spaces collapsed.
pub fn matches(pattern: &str, command: &str) -> bool {
    let command = squash(command);
    match pattern.trim().strip_suffix('*') {
        Some(prefix) => command.starts_with(&squash(prefix)),
        None => command == squash(pattern),
    }
}

fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether every part of a shell command line (split at `&&`, `||`, `;`, `|` and new lines,
/// leading `NAME=value` assignments left out) matches one of `patterns`.
pub fn within(patterns: &[String], command: &str) -> bool {
    let command = unwrap_shell(command);
    let mut parts = command
        .split(['\n', ';', '&', '|'])
        .map(skip_assignments)
        .filter(|part| !part.is_empty())
        .peekable();
    parts.peek().is_some()
        && parts.all(|part| patterns.iter().any(|pattern| matches(pattern, part)))
}

/// The commands of `ran` that fall outside `patterns`; `None` when all are inside.
pub fn deviations(patterns: &[String], ran: &[String]) -> Option<ShellDeviations> {
    let mut found = ShellDeviations::default();
    for command in ran.iter().filter(|command| !command.trim().is_empty()) {
        if !within(patterns, command) {
            found.add(command);
        }
    }
    (found.count > 0).then_some(found)
}

fn skip_assignments(part: &str) -> &str {
    let mut rest = part.trim();
    while let Some((word, tail)) = rest.split_once(char::is_whitespace) {
        let assignment = word.split_once('=').is_some_and(|(name, _)| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        });
        if !assignment {
            break;
        }
        rest = tail.trim_start();
    }
    rest
}

/// Codex reports a command as the shell call that ran it (`/bin/bash -lc 'cargo fmt'`); the
/// command inside is what the patterns name.
fn unwrap_shell(command: &str) -> String {
    let command = command.trim();
    let mut words = command.splitn(3, char::is_whitespace);
    let (Some(shell), Some(flag), Some(script)) = (words.next(), words.next(), words.next()) else {
        return command.to_owned();
    };
    let program = shell.rsplit('/').next().unwrap_or(shell);
    if !matches!(program, "bash" | "sh" | "zsh") || !matches!(flag, "-c" | "-lc") {
        return command.to_owned();
    }
    let script = script.trim();
    for quote in ['\'', '"'] {
        if let Some(inner) = script
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
        {
            return inner.to_owned();
        }
    }
    script.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn list(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    #[test]
    fn a_command_outside_the_patterns_is_a_deviation_and_one_inside_is_not() {
        let patterns = list(&["cargo fmt*", "git log*"]);
        let ran = list(&[
            "cargo fmt --all",
            "git log --oneline -5",
            "CARGO_TARGET_DIR=/var/tmp/x cargo fmt",
            "/bin/bash -lc 'git log -1'",
            "rm -rf target",
            "cargo fmt && curl example.com",
        ]);
        let found = deviations(&patterns, &ran).expect("two deviations");
        assert_eq!(found.count, 2);
        assert_eq!(
            found.commands,
            ["rm -rf target", "cargo fmt && curl example.com"]
        );
        assert_eq!(deviations(&patterns, &ran[..4]), None);
    }

    #[test]
    fn a_pattern_without_a_star_matches_the_whole_command() {
        assert!(matches("git status", "git  status"));
        assert!(!matches("git status", "git status --short"));
        assert!(matches("git status*", "git status --short"));
    }

    #[test]
    fn deviations_keep_twenty_commands_cut_to_two_hundred_characters_and_count_all() {
        let long = "x".repeat(300);
        let ran: Vec<String> = (0..25).map(|_| long.clone()).collect();
        let found = deviations(&list(&["cargo*"]), &ran).unwrap();
        assert_eq!(found.count, 25);
        assert_eq!(found.commands.len(), MAX_DEVIATIONS);
        assert!(found.commands.iter().all(|c| c.chars().count() == 200));
        let mut total = found.clone();
        total.merge(found);
        assert_eq!(total.count, 50);
        assert_eq!(total.commands.len(), MAX_DEVIATIONS);
    }

    #[test]
    fn patterns_and_reasons_are_checked() {
        assert_eq!(
            clean_patterns(&list(&[" cargo fmt* "])).unwrap(),
            ["cargo fmt*"]
        );
        assert!(clean_patterns(&list(&["*"])).is_err());
        assert!(clean_patterns(&list(&[""])).is_err());
        assert!(clean_reason("two\nlines").is_err());
        assert!(clean_reason("  ").is_err());
        assert_eq!(
            clean_reason(" bisect a flaky test ").unwrap(),
            "bisect a flaky test"
        );
    }
}
