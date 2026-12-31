use std::sync::LazyLock;

use regex::Regex;

static SENTENCE_END: LazyLock<Regex> = LazyLock::new(|| Regex::new(r";|[.!?](?:\s+|$)").unwrap());
static TEST_REQUEST: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        \brun\s+(?:(?:the|all|full|entire|whole|unit|integration|workspace|only|your|own|crate)\s+)*(?:tests|test\s+suites?)\b
        | \brun\s+(?:the\s+)?(?:full|entire|whole)\s+test\b
        | \b(?:never\s+end\s+your\s+turn\s+before|make\s+sure|keep\s+going\s+until)\s+
            (?:the\s+|your\s+(?:own\s+)?)?tests\s+pass\b
        | \brun\s+clippy\b
        | \b(?:end|finish)\s+with\s+fmt\s*,\s*clippy\s*,?\s+and\s+tests?\b
        | \breport\s+(?:the\s+)?test\s+counts\b
        | \b(?:execute|launch|kick\s+off|start)\s+
            (?:(?:the|all|full|entire|whole|unit|integration|workspace|your|own|crate)\s+)*
            (?:tests|test\s+suites?|suite)\b
        | \b(?:print|show|list|report)\s+(?:the\s+)?(?:pass(?:/|\s+and\s+|\s*,\s*)fail|passed\s+and\s+failed)\s+(?:counts?|totals?|numbers?)\b
        | \brun\s+(?:(?:the|whole|full|entire)\s+)+suite\b
        | \bpassed\s*,\s*failed\s*,?\s+and\s+ignored\b",
    )
    .unwrap()
});
static BARE_CARGO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bcargo\s+(?:\+\S+\s+)?(?:test|clippy)(?:[^\w-]|$)").unwrap()
});
static CARGO_AT_SENTENCE_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^\s*(?:[a-z_][a-z0-9_]*=[^\s]*\s+)*$").unwrap());
static CARGO_REQUEST_BEFORE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:run|runs|running|execute|launch|start|invoke|call|then|and)\b|\b(?:verify|check)\s+with\b",
    )
    .unwrap()
});
static CARGO_PASS_AFTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:must|should)\s+pass\b|\bneeds\s+to\s+pass\b").unwrap());
static NEGATION: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:do\s+not|don['’]t|never|no\s+need|without)\b").unwrap());
/// The merge gate or queue as the subject, right before its verb: what it does is a description.
static GATE_SUBJECT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        ^\s*(?:[-+]\s+)?(?:(?:the|our)\s+)?(?:merge\s+(?:gate|queue)|gate)
        (?:\s+(?:will|would|can|could|may|might|must|should|does|also|then|always|still|now|itself))*
        (?:\s+(?:reports?|records?|prints?|shows?|lists?)(?:\s+the)?)?
        \s*$",
    )
    .unwrap()
});
/// The same subject before a cargo command, which may follow other commands the gate runs.
static GATE_COMMAND: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        ^\s*(?:[-+]\s+)?(?:(?:the|our)\s+)?(?:merge\s+(?:gate|queue)|gate)
        (?:\s+(?:will|would|can|could|may|might|must|should|does|also|then|always|still|now|itself))*
        \s+(?:runs?|executes?)\s+
        (?:
            (?:cargo\s+[\w-]+(?:\s+(?:-p\s+[\w-]+|-[\w=-]+))*|fmt|clippy|the\s+tests)
            (?:\s*,\s*(?:and\s+)?(?:then\s+)?|\s+and\s+(?:then\s+)?|\s*&&\s*)
        )*
        $",
    )
    .unwrap()
});
/// A parser that reads result counts, right before the counts it reads.
static PARSER_READS: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)
        \bparser\b[^,:]*?\b(?:reads?|reading|parses?|parsing|extracts?|extracting)\s+
        (?:(?:the|its|a|result|test|summary|run)\s+)*(?:counts?\s+(?:of\s+)?)?$",
    )
    .unwrap()
});
/// Words that turn a sentence about the gate back to the agent.
static AGENT_ADDRESSED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)\byourself\b|\bbefore\s+you\b").unwrap());
static QUOTED: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#""[^"\n]*"|“[^”\n]*”|`[^`\n]*`"#).unwrap());
/// Words that show a quoted span is content to write or explain, such as a guide, message or error.
static QUOTE_FRAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:says?|said|saying|reads?|quotes?|quoted|example|message|text|guide|error|output|heading|title|docs?|documentation|comment|label|string|line|shows?|shown|showing)\b",
    )
    .unwrap()
});
/// Words that address the agent before a quote, which keep the quoted span a request.
static QUOTE_DIRECTIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:run|runs|running|execute|launch|start|invoke|call|use|then|and|please|keep|kick|tell|ask|try|shows?\s+(?:the\s+)?(?:agent|worker))\b",
    )
    .unwrap()
});

/// Blank out quoted spans that the sentence introduces as content (`Write a guide that says: "Run
/// the tests."`), keeping byte offsets so the matches below still index the same text. A quote
/// after a request verb or with no framing word stays, so `Tell the agent: "Run the tests."` is
/// still refused.
fn mask_quoted_content(line: &str) -> String {
    let spans: Vec<_> = QUOTED
        .find_iter(line)
        .filter(|quote| {
            let before = &line[..quote.start()];
            // The sentence that holds the quote starts after the last sentence end before it.
            let sentence = before.rsplit(['.', '!', '?', ';']).next().unwrap_or(before);
            QUOTE_FRAME.is_match(sentence) && !QUOTE_DIRECTIVE.is_match(sentence)
        })
        .map(|quote| quote.range())
        .collect();
    let mut masked = line.to_owned();
    for span in spans {
        masked.replace_range(span.clone(), &" ".repeat(span.len()));
    }
    masked
}

/// Return the first task line asking the agent to run or pass tests, run clippy, or report test counts.
/// Quoted text that a guide, message or error is said to contain is content and is not a request.
pub fn asks_to_run_tests(task: &str) -> Option<String> {
    task.lines().map(str::trim).find_map(|line| {
        // Match through common Markdown formatting while keeping the original line for the error.
        let plain = mask_quoted_content(line).replace(['`', '*'], "");
        SENTENCE_END
            .split(&plain)
            .any(|sentence| {
                // Matches that only describe behaviour are passed over, so a later request counts.
                let describes = |subject: &Regex, start: usize| {
                    let before = &sentence[..start];
                    PARSER_READS.is_match(before)
                        || (subject.is_match(before) && !AGENT_ADDRESSED.is_match(sentence))
                };
                let other_request = TEST_REQUEST
                    .find_iter(sentence)
                    .find(|request| !describes(&GATE_SUBJECT, request.start()))
                    .is_some_and(|request| !NEGATION.is_match(&sentence[..request.start()]));
                let cargo_request = BARE_CARGO
                    .find_iter(sentence)
                    .find(|request| !describes(&GATE_COMMAND, request.start()))
                    .is_some_and(|request| {
                        let before = &sentence[..request.start()];
                        let after = &sentence[request.end()..];
                        (CARGO_AT_SENTENCE_START.is_match(before)
                            || CARGO_REQUEST_BEFORE.is_match(before)
                            || CARGO_PASS_AFTER.is_match(after))
                            && !NEGATION.is_match(before)
                    });
                other_request || cargo_request
            })
            .then(|| line.to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::asks_to_run_tests;

    #[test]
    fn flags_requests_to_run_tests_or_report_counts() {
        for line in [
            "Run `cargo test --workspace`.",
            "`CARGO CLIPPY --all-targets`",
            "Run `cargo +nightly test`.",
            "Run tests.",
            "Run the **tests**.",
            "Run the test suite.",
            "Run the full test.",
            "Run all unit tests.",
            "Run clippy.",
            "End with fmt, clippy and test.",
            "Finish with `fmt`, `clippy`, and `test`.",
            "Report the test counts.",
            "Include passed, failed and ignored counts.",
            "Include passed, failed, and ignored/skipped counts.",
            "Execute the test suite.",
            "Launch the whole suite before you finish.",
            "Kick off the suite.",
            "Start the unit tests.",
            "Print the pass/fail counts.",
            "Show the pass and fail counts.",
            "List the passed and failed totals.",
            "Report the pass/fail numbers.",
            "Run the suite.",
            "Run the whole suite.",
        ] {
            let task = format!("Update the parser.\n  {line}\nReply in English.");
            assert_eq!(asks_to_run_tests(&task).as_deref(), Some(line), "{task}");
        }
    }

    #[test]
    fn flags_requests_for_agent_to_verify_with_tests() {
        for line in [
            "Run only your own crate tests, and fix what fails before you finish.",
            "Never end your turn before your own tests pass.",
            "Make sure your tests pass before you report.",
            "Run the crate tests of what you changed.",
            "Keep going until the tests pass.",
        ] {
            let task = format!("Update the parser.\n  {line}\nReply in English.");
            assert_eq!(asks_to_run_tests(&task).as_deref(), Some(line), "{task}");
        }
    }

    #[test]
    fn skips_test_exclusions_and_references() {
        for task in [
            "Do not run the tests, the merge gate does.",
            "Read tests/mcp.rs lines 100 to 140 to see how the fixture is built.",
            "Add a test for the empty case.",
            "The gate runs the tests and resumes you with the failure.",
            "The gate handles the suite.",
            "The whole suite is the gate's job.",
            "Start with the parser.",
            "Launch the server.",
            "Show the tests file path.",
            "Open the file called tests and list its functions.",
            "Print the failed login count.",
            "Do not start the suite, the gate does.",
        ] {
            assert_eq!(asks_to_run_tests(task), None, "{task}");
        }
    }

    #[test]
    fn skips_negated_requests_and_feature_descriptions() {
        for task in [
            "Do not run the test suite, clippy or any cargo test.",
            "Don't run the tests.",
            "Don’t run the test suite.",
            "Never run clippy.",
            "No need to report the test counts.",
            "Make the change without running cargo test.",
            "cargo fmt only",
            "Add a test for an empty response.",
            "Add a button to run the test server.",
            "Document the cargo test-runner subcommand.",
        ] {
            assert_eq!(asks_to_run_tests(task), None, "{task}");
        }
    }

    #[test]
    fn only_flags_cargo_commands_when_requested() {
        for line in [
            "cargo clippy --all-targets",
            "RUSTFLAGS=-Dwarnings cargo clippy",
            "Run `cargo test --workspace`.",
            "Then cargo clippy.",
            "Verify with cargo test.",
            "cargo test must pass before you finish.",
        ] {
            let task = format!("Update the parser.\n  {line}\nReply in English.");
            assert_eq!(asks_to_run_tests(&task).as_deref(), Some(line), "{task}");
        }

        for task in [
            "The failure message gives the command ROOMIA_UPDATE_LANG=1 cargo test -p roomia-i18n --test catalog.",
            "The guide tells translators to use cargo test -p roomia-i18n to check their file.",
            "Do not run cargo test.",
        ] {
            assert_eq!(asks_to_run_tests(task), None, "{task}");
        }
    }

    #[test]
    fn accepts_quoted_content_that_a_guide_or_message_contains() {
        for line in [
            "Write a guide that says: \"Run the tests before you commit.\"",
            "Write the error message the guide shows: \"Run cargo test --workspace to see the failures.\"",
            "Add a guide line that reads “Run cargo clippy for lints.”",
            "The guide says: `cargo test -p roomia-i18n` checks a translation.",
            "Write the error text: \"cargo test failed, run cargo test again.\"",
            "Document the example: \"Run the test suite.\"",
        ] {
            assert_eq!(asks_to_run_tests(line), None, "{line}");
        }
    }

    #[test]
    fn accepts_quoted_command_after_should_or_must_in_a_bug_report() {
        for line in [
            "The bug report says the fix should be \"Run cargo test --workspace\" first.",
            "The bug report says the agent must \"run the tests\".",
            "The bug report says the error should show \"cargo clippy failed.\"",
        ] {
            assert_eq!(asks_to_run_tests(line), None, "{line}");
        }
    }

    #[test]
    fn still_refuses_unquoted_command_after_should_or_must() {
        for line in [
            "The bug report says the fix should run the tests.",
            "The bug report says the agent must run cargo test --workspace.",
            "The fix should run cargo clippy.",
        ] {
            let task = format!("Update the parser.\n  {line}\nReply in English.");
            assert_eq!(asks_to_run_tests(&task).as_deref(), Some(line), "{task}");
        }
    }

    #[test]
    fn still_refuses_quoted_requests_addressed_to_the_agent() {
        for line in [
            "Tell the agent: \"Run the tests.\"",
            "Write a guide that says: \"Do not run the tests.\" Then run cargo clippy.",
            "Guide: run \"cargo test\" to check.",
            "Write a guide and say \"Run the tests.\"",
            "Tell the agent the guide says \"run cargo test\".",
            "Run \"cargo test --workspace\".",
        ] {
            let task = format!("Update the parser.\n  {line}\nReply in English.");
            assert_eq!(asks_to_run_tests(&task).as_deref(), Some(line), "{task}");
        }
    }

    #[test]
    fn accepts_descriptions_of_the_gate_labels_and_parsers() {
        for task in [
            "The merge gate will run the tests.",
            "The merge queue should run clippy.",
            "The merge queue runs `cargo test --workspace`.",
            "The merge queue runs `cargo test --workspace` and `cargo clippy`.",
            "The button shows \"Run tests\".",
            "The parser reads the passed, failed and ignored counts.",
        ] {
            assert_eq!(asks_to_run_tests(task), None, "{task}");
        }
    }

    #[test]
    fn still_refuses_requests_beside_descriptions() {
        for line in [
            "The merge gate is slow, so run the tests.",
            "The merge gate runs the tests and report the test counts.",
            "The merge queue runs cargo test and you run cargo clippy.",
            "The merge queue runs cargo fmt, then cargo test yourself.",
            "Show the agent \"Run the tests.\"",
            "Fix the parser and report the test counts.",
        ] {
            let task = format!("Update the parser.\n  {line}\nReply in English.");
            assert_eq!(asks_to_run_tests(&task).as_deref(), Some(line), "{task}");
        }
    }

    #[test]
    fn negation_only_applies_before_a_match_in_the_same_sentence() {
        for task in [
            "Do not change the API. Run the tests.",
            "Don't run clippy! Run the tests.",
            "Do not change the API; run the tests.",
            "Run the tests and do not change the API.",
            "We never run clippy. Run the tests.",
        ] {
            assert_eq!(asks_to_run_tests(task).as_deref(), Some(task));
        }
        assert_eq!(
            asks_to_run_tests("Do not run clippy.\nRun the tests.").as_deref(),
            Some("Run the tests.")
        );
    }
}
