use super::*;
use crate::merge_queue::test_support::*;

#[test]
fn a_gate_is_held_only_for_low_memory_beside_another_gate() {
    let max = MEM_HOLD_MAX;
    // Low memory and another gate running: hold.
    assert!(hold_gate(Some(FLOOR - 1), FLOOR, 1, SEC, max));
    assert!(hold_gate(Some(0), FLOOR, 3, SEC, max));
    // Never the only running gate.
    assert!(!hold_gate(Some(0), FLOOR, 0, SEC, max));
    // Enough memory, exactly the floor, or unknown memory never holds.
    assert!(!hold_gate(Some(FLOOR), FLOOR, 2, SEC, max));
    assert!(!hold_gate(Some(FLOOR * 4), FLOOR, 2, SEC, max));
    assert!(!hold_gate(None, FLOOR, 2, SEC, max));
}

#[test]
fn a_held_gate_starts_anyway_after_the_longest_wait() {
    let max = MEM_HOLD_MAX;
    assert!(hold_gate(Some(0), FLOOR, 1, max - SEC, max));
    assert!(!hold_gate(Some(0), FLOOR, 1, max, max));
    assert!(!hold_gate(Some(0), FLOOR, 1, max + SEC, max));
}

fn run_of(killed: bool, timed_out: bool, low_memory: bool) -> TestOutcome {
    let state = if timed_out {
        TestState::TimedOut
    } else {
        TestState::Failed
    };
    TestOutcome {
        state,
        counts: None,
        excerpt: String::new(),
        reason: None,
        commands: vec![test_runner::TestCommandOutcome {
            folder: PathBuf::new(),
            command: "cargo test".into(),
            state,
            status: None,
            timed_out,
            killed,
            low_memory,
            retried: false,
            first_failure: None,
            excerpt: String::new(),
            counts: None,
        }],
        covered: Vec::new(),
    }
}

#[test]
fn a_kill_or_timeout_under_low_memory_blocks_as_out_of_memory() {
    for (killed, timed_out) in [(true, false), (false, true)] {
        let reason =
            out_of_memory_reason(&run_of(killed, timed_out, true), "abc12").expect("out of memory");
        assert!(
            reason.starts_with(
                "out of memory while the gate ran; retry with roomia merge retry abc12"
            ),
            "{reason}"
        );
        assert!(!reason.contains("signal"), "{reason}");
    }
}

#[test]
fn a_kill_or_timeout_with_enough_memory_or_a_plain_failure_keeps_its_wording() {
    assert_eq!(
        out_of_memory_reason(&run_of(true, false, false), "abc12"),
        None
    );
    assert_eq!(
        out_of_memory_reason(&run_of(false, true, false), "abc12"),
        None
    );
    // Low memory alone, without a kill or timeout, is not an out-of-memory block.
    assert_eq!(
        out_of_memory_reason(&run_of(false, false, true), "abc12"),
        None
    );
}
