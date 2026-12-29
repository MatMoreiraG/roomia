use super::*;

#[test]
fn present_log_counts_intervals_between_moving_frames_only() {
    let mut log = PresentLog::default();
    let start = Instant::now();
    let at = |ms| start + Duration::from_millis(ms);
    let cpu = Duration::from_millis(1);
    assert_eq!(log.presented(at(0), at(2), cpu), None);
    assert_eq!(log.presented(at(16), at(18), cpu), None);
    let line = log.stopped().expect("one interval");
    assert!(line.contains("2 moving frames"), "{line}");
    assert!(
        line.contains("present-to-present 16.00/16.00/16.00"),
        "{line}"
    );
    // The still time before the next movement is not an interval.
    assert_eq!(log.presented(at(500), at(502), cpu), None);
    assert_eq!(log.stopped(), None);
    // A full window reports itself, without the wait while the graph was off screen.
    log.presented(at(1000), at(1000), cpu);
    log.presented(at(3000), at(3000), cpu);
    let mut lines = (2..PRESENT_WINDOW as u64)
        .filter_map(|n| log.presented(at(3000 + n * 10), at(3000 + n * 10), cpu));
    let line = lines.next().expect("a line at the window's end");
    assert!(line.contains("1 gaps over 1 s"), "{line}");
    assert_eq!(lines.next(), None);
}

#[test]
fn the_label_cache_holds_four_times_the_label_limit() {
    set_label_limit(60);
    assert_eq!(LABEL_LINES.with_borrow(|lines| lines.keep), 240);
    set_label_limit(0);
    assert_eq!(LABEL_LINES.with_borrow(|lines| lines.keep), 4);
}
