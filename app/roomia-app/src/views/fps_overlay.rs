//! The debug FPS overlay: small monospace text in the bottom right corner of the app.
//!
//! Off by default. On with `[debug] fps_overlay = true` in the theme file (Settings, Misc, Debug
//! options), `ROOMIA_FPS=1` at start, or `Ctrl+Shift+F`. It never asks for a frame: it repaints
//! only when the app renders anyway, so an idle app shows 0 renders/s on purpose. Off, `fps` is
//! `None` and a render does none of this work.

use std::time::Instant;

use gpui::{
    AnyElement, Context, IntoElement, KeystrokeEvent, ParentElement, Styled, Window, div, px,
};

use super::{MemoryView, RoomiaApp, Tab, widgets::hsla};
use crate::state::{frame_stats::FrameStats, hardware::level_label};

/// Whether `ROOMIA_FPS` asks for the overlay at start (`1`, `true`, `on`).
pub(super) fn env_on() -> bool {
    std::env::var("ROOMIA_FPS")
        .is_ok_and(|value| matches!(value.trim(), "1" | "true" | "on" | "yes"))
}

/// `Ctrl+Shift+F`.
pub(super) fn is_toggle(event: &KeystrokeEvent) -> bool {
    let key = &event.keystroke;
    let modifiers = &key.modifiers;
    modifiers.control
        && modifiers.shift
        && !modifiers.alt
        && !modifiers.platform
        && key.key.eq_ignore_ascii_case("f")
}

impl RoomiaApp {
    pub(super) fn toggle_fps(&mut self, cx: &mut Context<Self>) {
        self.fps = match self.fps {
            Some(_) => None,
            None => Some(FrameStats::new()),
        };
        cx.notify();
    }

    /// Follows `debug.fps_overlay` when the theme changes it.
    pub(super) fn follow_theme_fps(&mut self, wanted: bool) {
        if wanted != self.fps_theme {
            self.fps_theme = wanted;
            self.fps = wanted.then(FrameStats::new);
        }
    }

    /// Counts this render and returns the overlay; `None` (and no work) while it is off.
    /// `started` is when the render began.
    pub(super) fn fps_overlay(&mut self, started: Option<Instant>) -> Option<AnyElement> {
        let started = started?;
        self.fps.as_ref()?;
        let on_graph = self.shown_tab() == Tab::Memory && self.memory.view == MemoryView::Graph;
        let now = self.fps_epoch.elapsed().as_secs_f64();
        let stats = self.fps.as_mut()?;
        let drawn = self.memory.graph.drawn.get();
        // The graph's build plus paint of its last frame, else this render's own build time.
        let ms = if on_graph && drawn.ms > 0.0 {
            drawn.ms
        } else {
            started.elapsed().as_secs_f32() * 1000.0
        };
        stats.record(now, ms);
        if on_graph {
            stats.record_steps(now, self.memory.graph.steps());
        }
        let ms_text = |ms: Option<f32>| ms.map_or("-".to_owned(), |ms| format!("{ms:.1}"));
        let first = format!(
            "{:.0} renders/s  last {} ms  worst {} ms",
            stats.fps(now),
            ms_text(stats.last_ms()),
            ms_text(stats.worst_ms(now)),
        );
        let second = if on_graph {
            format!(
                "sim {:.0} steps/s  nodes {}  labels {}  {}",
                stats.steps_per_second(now),
                drawn.nodes,
                drawn.labels,
                level_label(self.hardware.level, self.auto.graph_preset()),
            )
        } else {
            "graph not shown".to_owned()
        };
        let theme = &self.theme;
        let size = theme.sizes.text_small;
        Some(
            div()
                .absolute()
                .bottom(px(theme.sizes.pad_small))
                .right(px(theme.sizes.pad_small))
                .px(px(6.0))
                .py(px(3.0))
                .rounded(px(4.0))
                .bg(hsla(theme.colors.base.alpha(0.78)))
                .text_color(hsla(theme.colors.muted))
                .text_size(px(size))
                .font(self.fonts.mono.clone())
                .flex()
                .flex_col()
                .items_end()
                .child(first)
                .child(second)
                .into_any_element(),
        )
    }
}

/// The key observer: Ctrl+Shift+F flips the overlay whatever has the focus.
pub(super) fn on_key(
    app: &mut RoomiaApp,
    event: &KeystrokeEvent,
    _: &mut Window,
    cx: &mut Context<RoomiaApp>,
) {
    if is_toggle(event) {
        app.toggle_fps(cx);
    }
}
