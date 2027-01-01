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
fn a_star_covers_as_much_as_its_side() {
    for (start, end) in [(3.0, 4.0), (3.25, 4.25), (3.5, 5.1), (3.2, 3.9), (2.5, 6.5)] {
        let covered: f32 = pixel_runs(start, end)
            .map(|(_, count, part)| count * part)
            .sum();
        assert!(
            (covered - (end - start)).abs() < 1e-5,
            "{start}..{end}: {covered}"
        );
    }
}

#[test]
fn radial_gradients_decode_with_their_colour_and_a_linear_alpha() {
    let color = Color::rgba(0x112233, 0.75);
    let pixels = |radial: Radial| {
        let text = gpui::TextSystem::new(Arc::new(gpui::NoopTextSystem::new()));
        let renderer = gpui::SvgRenderer::new(Arc::new(()), Arc::new(text));
        let image = Image::from_bytes(ImageFormat::PNM, radial.pam())
            .to_image_data(renderer)
            .expect("a readable image");
        let side = i32::from(image.size(0).width) as usize;
        (side, image.as_bytes(0).expect("one frame").to_vec())
    };
    let at = |(side, bytes): &(usize, Vec<u8>), x: usize, y: usize| {
        let start = (y * side + x) * 4;
        bytes[start..start + 4].to_vec()
    };
    let glow = pixels(Radial::glow(color));
    let middle = glow.0 / 2;
    let centre = at(&glow, middle, middle);
    assert_eq!(centre[..3], [0x33, 0x22, 0x11], "BGR");
    assert!(centre[3] >= 188, "{centre:?}");
    let half = at(&glow, middle + (glow.0 - 2) / 4, middle)[3];
    assert!((94..=97).contains(&half), "{half}");
    assert_eq!(at(&glow, 0, middle)[3], 0);
    let sky = pixels(Radial::sky(color));
    assert!(at(&sky, middle, middle)[3] <= 2);
    assert_eq!(at(&sky, 0, 0)[3], 191);
}
