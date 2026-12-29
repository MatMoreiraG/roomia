use super::*;

/// With `ROOMIA_GRAPH_TIMING` set, prints the mean scene build and paint time (UI thread,
/// recording only; the GPU work is not in it) and the label cache's hits every 120 frames.
impl Scene {
    /// Nodes (or map dots) and labels (note or region names) this scene draws.
    pub(in crate::views) fn counts(&self) -> (u32, u32) {
        (
            self.nodes.len() as u32,
            (self.labels.len() + self.region_labels.len()) as u32,
        )
    }
}

pub(in crate::views) fn frame_timing(built: Duration, painted: Duration, scene: &Scene) {
    thread_local! {
        static ON: bool = std::env::var_os("ROOMIA_GRAPH_TIMING").is_some();
        static SUM: std::cell::Cell<(u32, Duration, Duration)> =
            const { std::cell::Cell::new((0, Duration::ZERO, Duration::ZERO)) };
    }
    if !ON.with(|on| *on) {
        return;
    }
    let (frames, build, paint) = SUM.get();
    let (frames, build, paint) = (frames + 1, build + built, paint + painted);
    if frames < 120 {
        SUM.set((frames, build, paint));
        return;
    }
    SUM.set((0, Duration::ZERO, Duration::ZERO));
    let (hits, misses, kept) = LABEL_LINES.with_borrow_mut(|lines| {
        let counts = (lines.hits, lines.misses, lines.lines.len());
        (lines.hits, lines.misses) = (0, 0);
        counts
    });
    eprintln!(
        "graph: build {:.2} ms, paint {:.2} ms per frame; {} nodes, {} labels; \
         label lines {hits} reused, {misses} shaped, {kept} kept",
        build.as_secs_f64() * 1000.0 / f64::from(frames),
        paint.as_secs_f64() * 1000.0 / f64::from(frames),
        scene.nodes.len(),
        scene.labels.len(),
    );
}

/// Moving frames summed into one `ROOMIA_GRAPH_PRESENT_TIMING` line.
pub(super) const PRESENT_WINDOW: usize = 120;
/// A longer wait between two presents means the graph left the screen: not a frame interval.
const PRESENT_GAP: Duration = Duration::from_secs(1);

/// Frame times of the moving graph, in milliseconds.
#[derive(Default)]
pub(super) struct PresentLog {
    /// When the previous moving frame's present returned; `None` after a still frame.
    last: Option<Instant>,
    /// Present return to the next present return.
    intervals: Vec<f64>,
    /// End of the graph's paint to present returned.
    submits: Vec<f64>,
    /// Scene build plus the graph's paint.
    cpu: Vec<f64>,
    gaps: u32,
}

impl PresentLog {
    /// One moving frame; returns the line to print when the window is full.
    pub(super) fn presented(
        &mut self,
        painted_at: Instant,
        now: Instant,
        cpu: Duration,
    ) -> Option<String> {
        let ms = |time: Duration| time.as_secs_f64() * 1000.0;
        if let Some(last) = self.last.replace(now) {
            let interval = now.duration_since(last);
            if interval > PRESENT_GAP {
                self.gaps += 1;
            } else {
                self.intervals.push(ms(interval));
            }
        }
        self.submits.push(ms(now.duration_since(painted_at)));
        self.cpu.push(ms(cpu));
        (self.submits.len() >= PRESENT_WINDOW)
            .then(|| self.report())
            .flatten()
    }

    /// The graph stopped moving: returns what is left, and ends the chain of intervals.
    pub(super) fn stopped(&mut self) -> Option<String> {
        self.last = None;
        let line = self.report();
        (self.intervals, self.submits, self.cpu, self.gaps) = Default::default();
        line
    }

    /// The window's line, emptying it; `None` with no interval in it.
    fn report(&mut self) -> Option<String> {
        if self.intervals.is_empty() {
            return None;
        }
        let spread = |values: &mut Vec<f64>| {
            values.sort_by(f64::total_cmp);
            let at = |q: f64| values[((values.len() - 1) as f64 * q).round() as usize];
            let text = format!("{:.2}/{:.2}/{:.2}", at(0.5), at(0.95), at(1.0));
            values.clear();
            text
        };
        let frames = self.submits.len();
        let gaps = std::mem::take(&mut self.gaps);
        Some(format!(
            "graph present: {frames} moving frames, ms median/p95/max: present-to-present {}, \
             paint end to present returned {}, graph build+paint {}; {gaps} gaps over 1 s \
             left out; GPU time not measured",
            spread(&mut self.intervals),
            spread(&mut self.submits),
            spread(&mut self.cpu),
        ))
    }
}

/// With `ROOMIA_GRAPH_PRESENT_TIMING` set, logs present-to-present intervals while the graph's
/// nodes move. GPUI owns the wgpu device and queue and gives no GPU timestamps. The nearest point
/// the app can see is a deferred call, which runs after the window's draw and `present` (surface
/// acquire, encode, submit, present) have returned; a GPU or compositor that falls behind shows
/// there as waiting. Call it from the graph's paint.
pub(in crate::views) fn present_timing(moving: bool, cpu: Duration, cx: &mut gpui::App) {
    thread_local! {
        static ON: bool = std::env::var_os("ROOMIA_GRAPH_PRESENT_TIMING").is_some();
        static LOG: RefCell<PresentLog> = RefCell::default();
    }
    if !ON.with(|on| *on) {
        return;
    }
    if !moving {
        if let Some(line) = LOG.with_borrow_mut(PresentLog::stopped) {
            eprintln!("{line}");
        }
        return;
    }
    let painted_at = Instant::now();
    cx.defer(move |_| {
        let now = Instant::now();
        if let Some(line) = LOG.with_borrow_mut(|log| log.presented(painted_at, now, cpu)) {
            eprintln!("{line}");
        }
    });
}
