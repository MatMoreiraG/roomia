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

#[test]
fn the_sky_has_the_mockups_stars() {
    let stars = stars();
    assert_eq!(stars.len(), 370);
    assert_eq!(stars.iter().filter(|star| star.side == 1.6).count(), 53);
    for star in stars {
        assert!((0.07..=0.36).contains(&star.alpha), "{star:?}");
        assert!(star.at.iter().all(|share| (0.0..=1.0).contains(share)));
    }
}

#[test]
fn a_star_is_a_square_of_its_side_between_pixels() {
    let bounds = Bounds::new(point(px(10.), px(20.)), size(px(800.), px(600.)));
    let sprites = star_sprites(Color::rgb(0x112233), bounds, 2.0);
    assert_eq!(sprites.len(), stars().len());
    for (star, sprite) in stars().iter().zip(&sprites) {
        assert_eq!(sprite.shape, PointShape::Square);
        assert!((sprite.radius.0 - star.side).abs() < 1e-5);
        let left = sprite.center.x.0 - sprite.radius.0;
        assert!((left - (10. + star.at[0] * 800.) * 2.0).abs() < 1e-2);
    }
}
