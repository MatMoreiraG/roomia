use super::*;
use crate::merge_queue::test_support::*;

#[test]
fn a_gate_is_held_only_for_low_memory_beside_another_gate() {
    let max = MEM_HOLD_MAX;
    // (free memory, other gates running, waited, held)
    for (free, running, waited, held) in [
        // Low memory and another gate running: hold.
        (Some(FLOOR - 1), 1, SEC, true),
        (Some(0), 3, SEC, true),
        // Never the only running gate.
        (Some(0), 0, SEC, false),
        // Enough memory, exactly the floor, or unknown memory never holds.
        (Some(FLOOR), 2, SEC, false),
        (Some(FLOOR * 4), 2, SEC, false),
        (None, 2, SEC, false),
        // A held gate starts anyway after the longest wait.
        (Some(0), 1, max - SEC, true),
        (Some(0), 1, max, false),
        (Some(0), 1, max + SEC, false),
    ] {
        assert_eq!(
            hold_gate(free, FLOOR, running, waited, max),
            held,
            "{free:?} {running} {waited:?}"
        );
    }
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
            skip_reason: None,
        }],
        covered: Vec::new(),
    }
}

#[test]
fn a_kill_or_timeout_under_low_memory_blocks_as_out_of_memory() {
    // (killed, timed out, low memory, blocks as out of memory)
    for (killed, timed_out, low_memory, blocks) in [
        (true, false, true, true),
        (false, true, true, true),
        // Enough memory keeps the failure's own wording.
        (true, false, false, false),
        (false, true, false, false),
        // Low memory alone, without a kill or timeout, is not an out-of-memory block.
        (false, false, true, false),
    ] {
        let reason = out_of_memory_reason(&run_of(killed, timed_out, low_memory), "abc12");
        if !blocks {
            assert_eq!(reason, None, "{killed} {timed_out} {low_memory}");
            continue;
        }
        let reason = reason.expect("out of memory");
        assert!(
            reason.starts_with(
                "out of memory while the gate ran; retry with roomia merge retry abc12"
            ),
            "{reason}"
        );
        assert!(!reason.contains("signal"), "{reason}");
    }
}
