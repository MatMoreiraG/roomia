//! Non-blocking warnings about weak task prompts before a call starts.

const NO_FILES_WARNING: &str =
    "The task names no files; naming the files and lines to read cuts input cost.";
const NO_ACCEPTANCE_WARNING: &str = "The task says no way to tell it is done.";
const SEVERAL_GOALS_WARNING: &str = "Several goals in one task; one goal per call lands more often (a three-goal job once hit its token cap and landed nothing).";
const WHOLE_REPO_WARNING: &str = "The task points at the whole repository; name the files.";
const NO_WRITE_LIMIT_WARNING: &str = "The task gives no write limit.";

const KNOWN_EXTENSIONS: &[&str] = &[
    ".rs", ".md", ".toml", ".json", ".yaml", ".yml", ".txt", ".sh", ".py", ".js", ".ts", ".tsx",
    ".jsx", ".html", ".css", ".sql", ".c", ".h", ".cpp", ".go", ".java", ".rb", ".lock", ".cfg",
    ".ini", ".xml", ".csv", ".log",
];

/// Return non-blocking warnings for weak task prompts.
///
/// Short probe tasks (under 200 characters, e.g. `"reply ok"`) get no warnings.
pub fn prompt_warnings(task: &str, read_only: bool) -> Vec<String> {
    let lower = task.to_ascii_lowercase();
    if is_quick_probe(task, &lower) {
        return Vec::new();
    }

    let has_path = has_file_path(task);
    let mut warnings = Vec::new();

    if !has_path {
        warnings.push(NO_FILES_WARNING.to_owned());
    }
    if !has_acceptance_sign(&lower) {
        warnings.push(NO_ACCEPTANCE_WARNING.to_owned());
    }
    if has_several_goals(task) {
        warnings.push(SEVERAL_GOALS_WARNING.to_owned());
    }
    if points_at_whole_repo(&lower) {
        warnings.push(WHOLE_REPO_WARNING.to_owned());
    }
    if !read_only
        && !has_path
        && !lower.contains(".roomia/deliverables")
        && !lower.contains("deliverables/")
    {
        warnings.push(NO_WRITE_LIMIT_WARNING.to_owned());
    }

    warnings
}

fn is_quick_probe(task: &str, lower: &str) -> bool {
    if task.chars().count() >= 200 {
        return false;
    }
    let trimmed = lower.trim().trim_end_matches(|c: char| ".!?".contains(c));
    matches!(trimmed, "ping" | "hello" | "hi" | "ok" | "test")
        || [
            "reply ok",
            "reply with ok",
            "reply \"ok\"",
            "reply 'ok'",
            "say ok",
            "say hi",
            "say hello",
            "just reply",
            "health check",
            "healthcheck",
        ]
        .iter()
        .any(|cue| lower.contains(cue))
}

fn has_file_path(task: &str) -> bool {
    task.split_whitespace().any(looks_like_path)
}

fn looks_like_path(token: &str) -> bool {
    let trimmed = token
        .trim_start_matches(|c: char| "`'\"([<".contains(c))
        .trim_end_matches(|c: char| "`'\".,;:)]>".contains(c));
    if trimmed.is_empty() || trimmed.contains("://") {
        return false;
    }
    let without_line = strip_line_suffix(trimmed);
    let lower = without_line.to_ascii_lowercase();
    if lower.contains('/')
        && lower.len() > 1
        && !matches!(
            lower.as_str(),
            "and/or" | "or/and" | "yes/no" | "true/false"
        )
    {
        return true;
    }
    KNOWN_EXTENSIONS
        .iter()
        .any(|ext| lower.len() > ext.len() && lower.ends_with(ext))
}

fn strip_line_suffix(token: &str) -> &str {
    match token.rsplit_once(':') {
        Some((head, tail))
            if !head.is_empty()
                && !tail.is_empty()
                && tail.bytes().all(|b| b.is_ascii_digit() || b == b'-')
                && tail.bytes().any(|b| b.is_ascii_digit()) =>
        {
            head
        }
        _ => token,
    }
}

fn has_acceptance_sign(lower: &str) -> bool {
    if lower.contains("end with") {
        return true;
    }
    lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| {
            matches!(
                word,
                "done"
                    | "must"
                    | "should"
                    | "acceptance"
                    | "test"
                    | "tests"
                    | "pass"
                    | "passes"
                    | "passing"
                    | "passed"
                    | "expect"
                    | "expects"
                    | "expected"
            )
        })
}

fn has_several_goals(task: &str) -> bool {
    task.chars().count() > 1_500 && count_goal_lines(task) >= 3
}

/// The bullets under `Decided:` in a composed prompt are settled choices, not goals.
fn count_goal_lines(task: &str) -> usize {
    let mut in_decided = false;
    task.lines()
        .filter(|line| {
            in_decided = *line == "Decided:" || (in_decided && line.starts_with("- "));
            !in_decided && is_goal_line(line)
        })
        .count()
}

fn is_goal_line(line: &str) -> bool {
    let trimmed = line.trim_start();
    if let Some(rest) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("• "))
    {
        return !rest.trim().is_empty();
    }
    let digits = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits > 0 {
        let after = &trimmed[digits..];
        if let Some(rest) = after
            .strip_prefix(". ")
            .or_else(|| after.strip_prefix(") "))
        {
            return !rest.trim().is_empty();
        }
    }
    false
}

fn points_at_whole_repo(lower: &str) -> bool {
    ["whole repository", "entire repo", "every file"]
        .iter()
        .any(|phrase| lower.contains(phrase))
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomia_core::jobs::Brief;

    #[test]
    fn warns_when_no_file_path() {
        let warnings = prompt_warnings("Fix the parser bug so all tests pass.", true);
        assert_eq!(warnings, vec![NO_FILES_WARNING]);
    }

    #[test]
    fn warns_when_no_acceptance_sign() {
        let warnings = prompt_warnings(
            "Refactor crates/roomia-cli/src/calls.rs lines 60-135 for clarity.",
            false,
        );
        assert_eq!(warnings, vec![NO_ACCEPTANCE_WARNING]);
    }

    #[test]
    fn warns_when_several_goals_and_long() {
        let filler = "Details about the module behavior and constraints. ".repeat(35);
        let task = format!(
            "Update crates/roomia-cli/src/calls.rs; tests must pass.\n\
             1. Rewrite the parser in calls.rs.\n\
             2. Add new telemetry fields.\n\
             3. Reorganize the error types.\n\
             {filler}"
        );
        assert!(task.chars().count() > 1_500);
        let warnings = prompt_warnings(&task, false);
        assert_eq!(warnings, vec![SEVERAL_GOALS_WARNING]);
    }

    #[test]
    fn warns_when_pointing_at_whole_repo() {
        let warnings = prompt_warnings(
            "Audit the entire repo starting from Cargo.toml and report what must change.",
            true,
        );
        assert_eq!(warnings, vec![WHOLE_REPO_WARNING]);
    }

    #[test]
    fn warns_when_writable_task_gives_no_write_limit() {
        let warnings = prompt_warnings("Clean up the error handling so tests pass.", false);
        assert!(warnings.contains(&NO_WRITE_LIMIT_WARNING.to_owned()));

        let read_only_warnings =
            prompt_warnings("Clean up the error handling so tests pass.", true);
        assert!(!read_only_warnings.contains(&NO_WRITE_LIMIT_WARNING.to_owned()));
    }

    #[test]
    fn structured_fields_get_the_same_warnings() {
        let weak = Brief {
            goal: Some("Audit the entire repo.".to_owned()),
            ..Brief::default()
        };
        assert_eq!(
            prompt_warnings(&weak.prompt(""), true),
            vec![NO_FILES_WARNING, NO_ACCEPTANCE_WARNING, WHOLE_REPO_WARNING]
        );

        let complete = Brief {
            goal: Some("Add the warning.".to_owned()),
            location: Some("crates/roomia-cli/src/calls.rs".to_owned()),
            done: Some("it builds".to_owned()),
            ..Brief::default()
        };
        let warnings = prompt_warnings(&complete.prompt(""), false);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn decided_entries_are_not_counted_as_goals() {
        let brief = Brief {
            decided: vec!["Keep the current parser. ".repeat(25); 3],
            done: Some("tests pass".to_owned()),
            ..Brief::default()
        };
        let task = brief.prompt("Edit crates/roomia-cli/src/calls.rs.");
        assert!(task.chars().count() > 1_500);
        let warnings = prompt_warnings(&task, false);
        assert!(warnings.is_empty(), "{warnings:?}");
    }

    #[test]
    fn clean_tasks_and_quick_probes_fire_no_warnings() {
        for (task, read_only) in [
            (
                "Edit crates/roomia-cli/src/calls.rs lines 60-135 to add the warning. End with cargo fmt.",
                false,
            ),
            ("reply ok", false),
            ("Reply OK.", true),
        ] {
            let warnings = prompt_warnings(task, read_only);
            assert!(warnings.is_empty(), "{task}: {warnings:?}");
        }
    }
}
