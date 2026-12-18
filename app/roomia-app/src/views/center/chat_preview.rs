//! What the chair tiles add for the chat: which tiles open it, how many characters the activity
//! line gets, and the hover balloon with the last messages, model, effort and role.

use std::sync::Arc;

use gpui::{
    AnyView, App, AppContext, Context, Font, IntoElement, ParentElement, Render, Styled, Window,
    div, px,
};

use super::JobLine;
use crate::{state::chat::Who, theme::Theme, views::widgets::hsla};

/// Width of the hover balloon.
pub(super) const HOVER_WIDTH: f32 = 440.0;
/// Tallest the balloon grows: 3 messages of 2 lines, plus the identity line.
pub(super) const HOVER_HEIGHT: f32 = 122.0;
/// Gap kept between the balloon and the window edge.
const EDGE: f32 = 8.0;
/// Messages shown in the balloon.
pub(super) const HOVER_MESSAGES: usize = 3;

/// The balloon size for a window of `viewport` (width, height): never larger than the design
/// size, and never wider or taller than the window minus the edge gap.
pub(super) fn hover_size(viewport: (f32, f32)) -> (f32, f32) {
    (
        HOVER_WIDTH.min((viewport.0 - 2.0 * EDGE).max(0.0)),
        HOVER_HEIGHT.min((viewport.1 - 2.0 * EDGE).max(0.0)),
    )
}

/// The job whose chat a tile opens: any occupied chair, finished ones included. Free chairs are
/// inert.
pub(super) fn opens_chat(job: Option<&JobLine>) -> Option<&str> {
    job.map(|job| job.id.as_str())
}

/// Mono characters that fit a tile's detail row at `tile_width` once `indent` is taken off
/// (mono advance is about 0.6 em): about 17 at the minimum tile width of 174 px.
pub(super) fn activity_chars(tile_width: f32, text_small: f32, indent: f32) -> usize {
    ((tile_width - indent) / (text_small * 0.6))
        .floor()
        .max(0.0) as usize
}

/// One line with the model (or agent), effort and role of a job, for the balloon.
pub(super) fn identity(job: &JobLine, model: Option<String>) -> String {
    let mut text = model.unwrap_or_else(|| job.agent.clone());
    if let Some(effort) = job.effort {
        text.push_str(&format!(" · {}", effort.name()));
    }
    if let Some(role) = &job.role {
        text.push_str(&format!(" ({role})"));
    }
    text
}

struct Preview {
    identity: String,
    messages: Vec<(Who, String)>,
    theme: Arc<Theme>,
    font: Font,
}

impl Render for Preview {
    fn render(&mut self, window: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let viewport = window.viewport_size();
        let (width, height) = hover_size((f32::from(viewport.width), f32::from(viewport.height)));
        div()
            .w(px(width))
            .max_h(px(height))
            .overflow_hidden()
            .flex()
            .flex_col()
            .px(px(s.pad_small * 0.75))
            .py(px(s.pad_small * 0.25))
            .rounded(px(theme.radii.button))
            .bg(hsla(c.raised))
            .border_1()
            .border_color(hsla(c.line))
            .font(self.font.clone())
            .text_size(px(s.text_small))
            .text_color(hsla(c.text))
            .child(div().text_color(hsla(c.faint)).child(self.identity.clone()))
            .children(self.messages.iter().map(|(who, text)| {
                let name = match who {
                    Who::Leader => "leader",
                    Who::Agent => "agent",
                };
                div()
                    .flex()
                    .gap(px(s.small))
                    .child(div().flex_none().text_color(hsla(c.muted)).child(name))
                    .child(div().flex_1().min_w_0().child(text.clone()))
            }))
    }
}

/// The tooltip builder of a chair tile. `messages` come already masked by `recent_messages`.
pub(super) fn balloon(
    identity: String,
    messages: Vec<(Who, String)>,
    theme: Arc<Theme>,
    font: Font,
) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    move |_, cx| {
        let preview = Preview {
            identity: identity.clone(),
            messages: messages.clone(),
            theme: theme.clone(),
            font: font.clone(),
        };
        cx.new(|_| preview).into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hover_size_is_the_design_size_in_a_big_window() {
        assert_eq!(hover_size((1600.0, 900.0)), (440.0, 122.0));
    }

    #[test]
    fn hover_size_shrinks_to_a_small_window() {
        assert_eq!(hover_size((300.0, 100.0)), (284.0, 84.0));
        assert_eq!(hover_size((4.0, 4.0)), (0.0, 0.0));
    }

    #[test]
    fn minimum_tile_gets_about_17_chars() {
        let n = activity_chars(174.0, 10.0, 70.0);
        assert!((15..=19).contains(&n), "{n}");
        assert_eq!(activity_chars(10.0, 10.0, 70.0), 0);
    }

    #[test]
    fn only_occupied_chairs_open_a_chat() {
        assert_eq!(opens_chat(None), None);
    }
}
