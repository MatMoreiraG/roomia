use roomia_core::jobs::Status;

use super::*;
use crate::state::{chat::MASK, room::program_of};

/// The waveform of a working chair: its bars and its size in pixels.
const WAVE_BARS: usize = 12;
const WAVE_HEIGHT: f32 = 20.0;
/// One sweep of a bar, and how far each bar runs ahead of the one before it, in seconds.
const WAVE_PERIOD: f64 = 1.25;
const WAVE_DELAY: f64 = 0.17;

/// The dock cards of the mockup, in pixels.
const COLUMNS: usize = 5;
const CARD_HEIGHT: f32 = 104.0;
const CARD_GAP: f32 = 10.0;
/// A tile narrower than this is compact: the model takes its own line under the status, and
/// the moving bars and the tick give their room to the role.
const COMPACT_BELOW: f32 = 200.0;
const COMPACT_HEIGHT: f32 = 116.0;
/// The mockup's gap under `max-width: 1160px`.
const COMPACT_GAP: f32 = 6.0;
/// A window no taller than this (the mockup's short dock) shows two rows before it scrolls.
const SHORT_WINDOW: f32 = 830.0;
/// The round badge with the provider's mark, and the mark inside it.
const BADGE_SIZE: f32 = 30.0;
const CARD_GLYPH: f32 = 19.0;
/// The title row over the cards, and the separator above it.
const HEAD_HEIGHT: f32 = 43.0;
const SEPARATOR: f32 = 1.0;
/// How far a card rises under the pointer, and how long that takes.
const HOVER_LIFT: f32 = 2.0;
const HOVER_MS: f32 = 180.0;

/// How the chair tiles fit the room they have.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Fit {
    columns: usize,
    /// Rows shown before the tiles scroll.
    rows: usize,
    compact: bool,
    height: f32,
    gap: f32,
}

/// The fit of tiles no narrower than `min_tile` in a grid `width` wide. Both measures are zero
/// before the first frame, which draws the mockup's full size.
fn fit(width: f32, window_height: f32, min_tile: f32) -> Fit {
    let mut fit = Fit {
        columns: COLUMNS,
        rows: 4,
        compact: false,
        height: CARD_HEIGHT,
        gap: CARD_GAP,
    };
    if window_height > 0.0 && window_height <= SHORT_WINDOW {
        fit.rows = 2;
    }
    if width <= 0.0 {
        return fit;
    }
    let columns = ((width + COMPACT_GAP) / (min_tile + COMPACT_GAP)) as usize;
    fit.columns = columns.clamp(1, COLUMNS);
    let tile = (width - (fit.columns - 1) as f32 * CARD_GAP) / fit.columns as f32;
    if tile < COMPACT_BELOW {
        fit.compact = true;
        fit.height = COMPACT_HEIGHT;
        fit.gap = COMPACT_GAP;
    }
    fit
}

impl RoomiaApp {
    fn chairs_fit(&self) -> Fit {
        let motion = self.center.motion.borrow();
        fit(
            motion.chairs_width,
            motion.chairs_window_height,
            self.theme.sizes.chair_min_width,
        )
    }

    /// Records the size the tiles have to fit, and draws again when that changes their fit.
    fn chairs_probe(&self) -> impl IntoElement + use<> {
        let state = self.center.motion.clone();
        let min_tile = self.theme.sizes.chair_min_width;
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let width = f32::from(bounds.size.width);
                let height = f32::from(window.viewport_size().height);
                let mut state = state.borrow_mut();
                let before = fit(state.chairs_width, state.chairs_window_height, min_tile);
                state.chairs_width = width;
                state.chairs_window_height = height;
                if fit(width, height, min_tile) != before {
                    window.request_animation_frame();
                }
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full()
    }

    /// `toggle` raises the chairs; it ends the title row.
    pub(super) fn chairs_strip(
        &self,
        room: Option<&Path>,
        toggle: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let details = room.and_then(|room| self.pane_details(room));
        let (meta, body, body_height) = match details {
            Some(Details::Ready(details)) => {
                let testing = details
                    .chairs
                    .iter()
                    .filter(|chair| chair.job.as_ref().is_some_and(JobLine::testing))
                    .count();
                let review = details
                    .chairs
                    .iter()
                    .filter(|chair| {
                        chair
                            .job
                            .as_ref()
                            .is_some_and(|job| job.state == JobState::Review)
                    })
                    .count();
                let mut meta = chairs_meta(
                    &details.name,
                    details.chairs_total,
                    details.chairs_busy,
                    testing,
                    review,
                );
                if details.unread > 0 {
                    meta.push_str(&words::unread_suffix(details.unread));
                }
                let foreign = self
                    .center
                    .busy_elsewhere
                    .iter()
                    .filter(|chair| chair.room != details.room);
                let tile_count = details.chairs.len() + foreign.clone().count();
                let fit = self.chairs_fit();
                let rows = tile_count.div_ceil(fit.columns).clamp(1, fit.rows);
                let grid_height = HOVER_LIFT
                    + s.chair_tiles_height(rows, fit.height)
                    + (rows - 1) as f32 * (fit.gap - s.icon_gap);
                let body = if tile_count == 0 {
                    self.chairs_note(words::no_chairs_configured())
                } else {
                    div()
                        .id(SharedString::from(format!(
                            "chairs-{}",
                            details.room.display()
                        )))
                        .w_full()
                        .min_w_0()
                        // Its own limit, so that more rows than fit scroll.
                        .max_h(px(grid_height))
                        .overflow_y_scroll()
                        // Room for the card that rises under the pointer.
                        .pt(px(HOVER_LIFT))
                        .child(
                            div()
                                .grid()
                                .grid_cols(fit.columns as u16)
                                .flex_none()
                                .min_w_0()
                                .gap(px(fit.gap))
                                .children(details.chairs.iter().enumerate().map(
                                    |(index, chair)| {
                                        self.chair(
                                            &details.room,
                                            &details.workspace,
                                            (index, chair),
                                            cx,
                                        )
                                    },
                                ))
                                .children(foreign.enumerate().map(|(index, chair)| {
                                    self.foreign_chair(details.chairs.len() + index, chair, cx)
                                })),
                        )
                        .into_any_element()
                };
                let body = div()
                    .relative()
                    .w_full()
                    .min_w_0()
                    .min_h_0()
                    .child(self.chairs_probe())
                    .child(body)
                    .into_any_element();
                let mut body_height = grid_height;
                let body = match details.load_error.as_deref() {
                    Some(error) => {
                        let error_height = s.free_chair_height() * 2.0;
                        body_height += error_height;
                        div()
                            .w_full()
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(
                                self.load_error_note(error)
                                    .id("chairs-load-error")
                                    .flex_none()
                                    .max_h(px(error_height))
                                    .overflow_y_scroll(),
                            )
                            .child(body)
                            .into_any_element()
                    }
                    None => body,
                };
                (meta, body, body_height)
            }
            Some(Details::Failed(error)) => {
                let body_height = s.busy_chair_height() + s.free_chair_height();
                let body = self
                    .load_error_note(error)
                    .id("chairs-load-error")
                    .max_h(px(body_height))
                    .overflow_y_scroll()
                    .into_any_element();
                (String::new(), body, body_height)
            }
            _ => {
                let text = if room.is_some() {
                    words::reading_room()
                } else {
                    words::select_room_chairs()
                };
                (String::new(), self.chairs_note(text), s.free_chair_height())
            }
        };
        // The height follows the content: one row of chairs, more only when they wrap.
        // `body_height` is the most it grows before the body scrolls.
        if !matches!(details, Some(Details::Ready(_))) {
            // A room that cannot show its chairs keeps a card around the note.
            return card(
                theme,
                self.pane_tint(room, details),
                card_head(theme, words::fact_chairs(), meta).children(toggle),
                body,
            )
            .flex_none()
            .max_h(px(s.card_height_with_body(body_height)));
        }
        // The chairs stand on the center's own background, under one separator.
        let head = div()
            // The lift's room above the cards is part of the title row.
            .h(px(HEAD_HEIGHT - HOVER_LIFT))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(9.0))
            .min_w_0()
            .child(chairs_head_glyph(hsla(self.ink())))
            .child(
                div()
                    .flex_none()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(self.ink()))
                    .child(words::fact_chairs()),
            )
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(12.0))
                    .text_color(hsla(theme.colors.muted))
                    .child(meta),
            )
            .child(div().flex_1())
            .children(toggle);
        div()
            .flex()
            .flex_col()
            .flex_none()
            .min_w_0()
            .border_t_1()
            .border_color(hsla(theme.colors.line))
            .max_h(px(SEPARATOR + HEAD_HEIGHT - HOVER_LIFT + body_height))
            .child(head)
            .child(body)
    }

    /// One cell of the grid. `paint` draws the card for the hover progress (0 to 1); the cell
    /// keeps its place while the card rises under the pointer or arrives as the dock lowers.
    fn dock_card(
        &self,
        key: String,
        index: usize,
        paint: impl FnOnce(f32) -> AnyElement,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let moving = super::motion::moving();
        let (hover, hovering) = self
            .center
            .motion
            .borrow()
            .hover(&key, moving.then_some(HOVER_MS));
        let (arrival, arriving) = self.center.motion.borrow().card_arrival(index);
        let scale = 0.8 + 0.2 * arrival;
        let height = self.chairs_fit().height;
        let lift = if moving { HOVER_LIFT * hover } else { 0.0 };
        let top = 0.65 * height * (1.0 - arrival) + height * (1.0 - scale) * 0.5 - lift;
        div()
            .id(SharedString::from(format!("card-{key}")))
            .relative()
            .min_w_0()
            .h(px(height))
            .on_hover(cx.listener(move |this, hovered, _, cx| {
                this.center
                    .motion
                    .borrow_mut()
                    .set_hover(&key, *hovered, HOVER_MS);
                cx.notify();
            }))
            .child(
                div()
                    .absolute()
                    .top(px(top))
                    .left(gpui::relative((1.0 - scale) * 0.5))
                    .w(gpui::relative(scale))
                    .h(px(height * scale))
                    .flex()
                    .flex_col()
                    .opacity(arrival.clamp(0.0, 1.0))
                    .child(paint(hover)),
            )
            .when(hovering || arriving, |el| el.child(super::motion::frames()))
            .into_any_element()
    }

    /// The card of an occupied chair, at `hover` progress of its pointer transition.
    fn card_base(&self, hover: f32) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let mix = super::motion::mix;
        // The mockup's padding of a narrow or short dock.
        let (top, side, bottom) = if self.chairs_fit().compact {
            (9.0, 10.0, 9.0)
        } else {
            (12.0, 14.0, 10.0)
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .justify_between()
            .gap(px(4.0))
            .pt(px(top))
            .px(px(side))
            .pb(px(bottom))
            .rounded(px(theme.radii.chair))
            .overflow_hidden()
            .bg(hsla(mix(c.raised, c.hover, hover)))
            .border_1()
            .border_color(hsla(mix(c.line, c.accent_2, hover)))
            .text_color(hsla(mix(c.muted, self.ink(), hover)))
            .line_height(gpui::relative(1.42))
            .whitespace_nowrap()
    }

    /// The round badge of a card: the agent's mark in its provider's colour.
    fn chair_badge(&self, glyph: ChairGlyph, program: &str) -> Div {
        let theme = &self.theme;
        div()
            .size(px(BADGE_SIZE))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(hsla(theme.colors.sidebar))
            .child(chair_glyph(theme, glyph, CARD_GLYPH, theme.tint(program)))
    }

    /// The mockup's `--ink`: the colour of names and of hovered text.
    pub(super) fn ink(&self) -> Color {
        let c = &self.theme.colors;
        super::motion::mix(c.text, c.accent_3, 0.27)
    }

    fn foreign_chair(&self, index: usize, chair: &BusyChair, cx: &mut Context<Self>) -> AnyElement {
        let theme = &self.theme;
        let mut name = self.room_name(&chair.room);
        if let Some(hint) = self
            .shell
            .list
            .position(&chair.room)
            .and_then(|index| self.shell.list.rows[index].hint.as_deref())
        {
            name.push_str(&format!(" ({hint})"));
        }
        let identity = format!(
            "{} #{} · {}",
            self.short(&chair.room),
            chair.number,
            chair.agent
        );
        let messages = self.chat_recent(&chair.room, &chair.job_id, chat_preview::HOVER_MESSAGES);
        let (room, job_id) = (chair.room.clone(), chair.job_id.clone());
        let origin = self.shown_tab();
        let id = SharedString::from(format!(
            "foreign-chair-{}-{}",
            chair.room.display(),
            chair.number
        ));
        let card = self
            .card_base(0.0)
            .id(id.clone())
            .cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                this.open_chat(room.clone(), job_id.clone(), origin, cx);
            }))
            .tooltip(chat_preview::balloon(
                identity,
                messages,
                theme.clone(),
                self.fonts.ui.clone(),
            ));
        let number = chair.number;
        let agent = chair.agent.clone();
        let program = program_of(&agent);
        let glyph = ChairGlyph::Agent(icon_style::icon(theme, &agent, program));
        let badge = self.chair_badge(glyph, program);
        let ink = self.ink();
        let (raised, hover_bg) = (theme.colors.raised, theme.colors.hover);
        let (line, accent, muted) = (theme.colors.line, theme.colors.accent_2, theme.colors.muted);
        self.dock_card(
            id.to_string(),
            index,
            move |hover| {
                let mix = super::motion::mix;
                card.bg(hsla(mix(raised, hover_bg, hover)))
                    .border_color(hsla(mix(line, accent, hover)))
                    .text_color(hsla(mix(muted, ink, hover)))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .min_w_0()
                            .child(badge)
                            .child(
                                div()
                                    .min_w_0()
                                    .text_size(px(14.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(hsla(ink))
                                    .truncate()
                                    .child(agent),
                            ),
                    )
                    .child(div().text_size(px(13.0)).truncate().child(name))
                    .child(div().text_size(px(11.5)).child(format!("#{number}")))
                    .into_any_element()
            },
            cx,
        )
    }

    /// Why the room cannot be read. The error names the file it came from.
    pub(super) fn load_error_note(&self, error: &str) -> Div {
        let theme = &self.theme;
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .text_size(px(theme.sizes.text_label))
            .text_color(hsla(theme.colors.bad))
            .child(words::room_unreadable())
            .child(error.to_owned())
            .child(
                div()
                    .text_color(hsla(theme.colors.muted))
                    .child(words::restart_if_updated()),
            )
    }

    fn chairs_note(&self, text: &'static str) -> AnyElement {
        let s = &self.theme.sizes;
        note(&self.theme, text)
            .py(px(s.tiny))
            .line_height(px(s.chair_line_height()))
            .whitespace_nowrap()
            .text_ellipsis()
            .into_any_element()
    }

    fn chair(
        &self,
        room: &Path,
        workspace: &Path,
        (index, chair): (usize, &Chair),
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let (glyph, _) = agent_icon::chair_icon(
            chair.job.as_ref().map(|job| job.program.as_str()),
            chair.job.as_ref().map(|job| job.state),
            theme,
        );
        // The glyph follows the theme's icon style.
        let glyph = chair.job.as_ref().map_or(glyph, |job| {
            ChairGlyph::Agent(icon_style::icon(theme, &job.agent, &job.program))
        });
        let key = format!("{}-{}", room.display(), chair.number);
        let ink = self.ink();
        let Some(job) = &chair.job else {
            let tip = format!(
                "{} · {}",
                words::chair_number(chair.number),
                words::chair_free()
            );
            let id = SharedString::from(format!("chair-free-{key}"));
            let (faint, hover_bg, line, accent) = (c.faint, c.hover, c.line, c.accent_2);
            let theme = theme.clone();
            let radius = theme.radii.chair;
            let font = self.fonts.ui.clone();
            let width = s.chair_tooltip_width;
            return self.dock_card(
                key,
                index,
                move |hover| {
                    let mix = super::motion::mix;
                    let color = mix(faint, ink, hover);
                    div()
                        .id(id)
                        .flex_1()
                        .min_h_0()
                        .flex()
                        .flex_col()
                        .items_center()
                        .justify_center()
                        .gap(px(6.0))
                        .rounded(px(radius))
                        .border_1()
                        .border_dashed()
                        .border_color(hsla(mix(line, accent, hover)))
                        .bg(hsla(hover_bg.fade(hover)))
                        .text_size(px(13.0))
                        .text_color(hsla(color))
                        .whitespace_nowrap()
                        .overflow_hidden()
                        .child(icon(Icon::Plus, 18.0, color))
                        .child(words::chair_available())
                        .tooltip(wrapped_tip(tip.into(), theme, font, width))
                        .into_any_element()
                },
                cx,
            );
        };
        let (fg, _) = state_colors(theme, job.state);
        let chair_group = SharedString::from(format!("chair-{}", chair.number));
        // A finished job stays until another job takes the chair: its result and final
        // duration replace the clock, and nothing on the tile moves.
        let finished = matches!(job.state, JobState::Finished(_));
        // The estimate is for the agent's work; a merge past it keeps the merging colour.
        let merging = matches!(job.state, JobState::Review | JobState::Merging);
        let over = !finished
            && !merging
            && job
                .estimate_minutes
                .is_some_and(|minutes| job.elapsed_seconds as f64 > minutes * 60.0);
        let progress = job
            .estimate_minutes
            .filter(|minutes| !finished && !merging && *minutes > 0.0)
            .map(|minutes| (job.elapsed_seconds as f64 / (minutes * 60.0)).clamp(0.0, 1.0) as f32);
        // Model and effort say what is working now, so a finished job no longer shows them.
        let model = job.model.as_deref().filter(|_| !finished).map(display_name);
        let effort = job.effort.filter(|_| !finished).map(|effort| {
            if model.is_some() {
                format!(" · {}", effort.name())
            } else {
                effort.name().to_owned()
            }
        });
        // The phase of a job waiting for review says more than the state's word.
        let status = job
            .phase
            .as_deref()
            .filter(|phase| job.state == JobState::Review && !phase.is_empty())
            .unwrap_or_else(|| job.state_text())
            .to_owned();
        let blue = super::motion::blue(c);
        let fg = if job.state == JobState::Working {
            blue
        } else {
            fg
        };
        let status_color = if over {
            c.warn
        } else if job.testing() || job.state == JobState::Review {
            c.muted
        } else {
            fg
        };
        // The characters that fit on a line of the narrowest tile.
        let indent = 2.0 * (s.pad_small + s.card_border_width);
        let chars = chat_preview::activity_chars(s.chair_min_width, s.text_small, indent);
        // The hover also says the plan and what the agent is doing right now.
        let mut hover_identity =
            chat_preview::identity(job, job.model.as_deref().map(display_name));
        if let Some(plan) = plan_label::plan_label(&job.agent, Some(&job.program)) {
            hover_identity.push_str(&format!(" · {plan}"));
        }
        if !finished && !merging {
            let activity = self.chat_activity(room, &job.id, usize::MAX);
            let activity = if activity.is_empty() {
                shown_progress(job.progress.as_deref(), self.hides_content())
            } else {
                activity
            };
            if !activity.is_empty() {
                let activity =
                    without_checkout(&activity, &job.folder, workspace, self.home.as_deref());
                hover_identity.push_str(&format!(" · {}", plain(&activity)));
            }
        }
        let focused = self.shell.selected() == Some(room);
        let running = focused && self.jobs.running.as_deref() == Some(job.id.as_str());
        let command_error = focused
            .then(|| self.jobs.command_error(&job.id, Instant::now()))
            .flatten();
        let action = chair_x::action(job.state);
        let asking =
            focused && action == Some(JobCommand::Cancel) && self.chair_prompt.asks(&job.id);
        // A command on its way, or its error, takes the status line.
        let notice = if running {
            Some(match action {
                Some(JobCommand::Dismiss) => words::freeing_chair().to_owned(),
                _ => words::cancelling().to_owned(),
            })
        } else {
            command_error.map(|error| {
                let line = error.lines().next().unwrap_or(error);
                let line = without_checkout(line, &job.folder, workspace, self.home.as_deref());
                clip_words(&plain(&line), chars)
            })
        };
        let compact = self.chairs_fit().compact;
        // Bars that move while the job is worked on or merged; a tick once it is done.
        let mark = match job.state {
            JobState::Working | JobState::Merging => {
                let color = if over { c.warn } else { blue };
                Some(self.waveform(chair.number.saturating_sub(1), color))
            }
            JobState::Finished(Status::Done) => Some(
                div()
                    .flex_none()
                    .text_size(px(16.0))
                    .text_color(hsla(c.good))
                    .child("✓")
                    .into_any_element(),
            ),
            _ => None,
        }
        .filter(|_| !compact);
        // Hidden until the pointer is over the tile; it overlays the right edge, so nothing moves.
        let x = action.filter(|_| !asking && !running).map(|action| {
            let (id, state) = (job.id.clone(), job.state);
            let room = room.to_owned();
            let tip = match action {
                JobCommand::Cancel => words::cancel_job_tip(),
                JobCommand::Dismiss => words::clear_chair_tip(),
            };
            div()
                .id(SharedString::from(format!("chair-x-{}", job.id)))
                .absolute()
                // Clear of the card's round corner.
                .top(px(s.pad_small))
                .right(px(s.pad_small))
                .size(px(s.chair_line_height()))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(theme.radii.button))
                .bg(hsla(c.raised))
                .border_1()
                .border_color(hsla(c.line))
                .cursor_pointer()
                .invisible()
                .group_hover(chair_group.clone(), |style| style.visible())
                .hover(|style| style.bg(hsla(c.hover)))
                .tooltip(wrapped_tip(
                    tip.into(),
                    theme.clone(),
                    self.fonts.ui.clone(),
                    s.chair_tooltip_width,
                ))
                .child(icon(Icon::Close, s.icon_small * 0.8, c.muted))
                .on_click(cx.listener(move |this, _, _, cx| {
                    // The tile under it opens the chat; this click is only the cancel.
                    cx.stop_propagation();
                    if this.shell.selected() == Some(room.as_path())
                        && let Some(command) = this.chair_prompt.press(&id, state)
                    {
                        this.run_job_command(command, &id, cx);
                    }
                    cx.notify();
                }))
        });
        let (job_text, tooltip) = chair_job_text(
            &job.title,
            &job.folder,
            workspace,
            self.home.as_deref(),
            s.chair_folder_chars,
        );
        let line = || {
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap(px(8.0))
                .min_w_0()
                .overflow_hidden()
        };
        let name = line()
            .h(px(BADGE_SIZE))
            .child(self.chair_badge(glyph, &job.program))
            .child(
                div()
                    .min_w_0()
                    .overflow_hidden()
                    .text_ellipsis()
                    .text_size(px(14.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(ink))
                    .child(job.agent.clone()),
            )
            .when_some(job.role.clone(), |el, role| {
                el.child(
                    div()
                        .min_w_0()
                        .overflow_hidden()
                        .text_ellipsis()
                        .text_size(px(11.0))
                        .text_color(hsla(c.muted.fade(0.8)))
                        .child(role),
                )
            })
            .when_some(mark, |el, mark| {
                el.child(div().flex_none().ml_auto().child(mark))
            });
        let task = div().flex_none().min_w_0().child(
            div()
                .id(SharedString::from(format!(
                    "chair-job-{}-{}",
                    self.shell.selection, job.id
                )))
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_size(px(13.0))
                .tooltip(wrapped_tip(
                    tooltip.into(),
                    theme.clone(),
                    self.fonts.ui.clone(),
                    s.chair_tooltip_width,
                ))
                .when(
                    finished || !theme.motion.chair_marquee || !super::motion::moving(),
                    |el| el.text_ellipsis().child(job_text.clone()),
                )
                .when(
                    !finished && theme.motion.chair_marquee && super::motion::moving(),
                    |el| {
                        el.child(marquee::line(
                            job_text.into(),
                            theme,
                            self.motion_frame.clone(),
                        ))
                    },
                ),
        );
        let has_model = model.is_some() || effort.is_some();
        // What is working: beside the status, or on its own line in a compact tile.
        let model_line = || {
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .items_center()
                .text_size(px(11.0))
                .text_color(hsla(c.muted))
                .when_some(model.clone(), |el, model| {
                    el.child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(model),
                    )
                })
                .when_some(effort.clone(), |el, effort| {
                    el.child(div().flex_none().child(effort))
                })
        };
        let second = (compact && has_model && notice.is_none()).then(|| line().child(model_line()));
        let state = line().text_size(px(11.5));
        let state = match notice {
            Some(notice) => state
                .text_color(hsla(if command_error.is_some() {
                    c.bad
                } else {
                    c.faint
                }))
                .child(notice),
            None => state
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.0))
                        .min_w_0()
                        .child(
                            div()
                                .size(px(6.0))
                                .flex_none()
                                .rounded_full()
                                .bg(hsla(status_color)),
                        )
                        .child(
                            div()
                                .min_w_0()
                                .overflow_hidden()
                                .text_ellipsis()
                                .text_color(hsla(status_color))
                                .child(status),
                        ),
                )
                .when(!compact, |el| el.child(model_line()))
                .child(
                    div()
                        .flex_none()
                        // Compact tiles have no model between the status and the clock.
                        .when(compact, |el| el.ml_auto())
                        .text_size(px(11.0))
                        .text_color(hsla(if over { c.warn } else { c.muted }))
                        .child(if finished {
                            duration(job.elapsed_seconds)
                        } else {
                            clock(job.elapsed_seconds)
                        }),
                ),
        };
        let card = self
            .card_base(0.0)
            .relative()
            .group(chair_group)
            .child(name)
            .when(asking, |el| el.child(self.chair_question(room, job, cx)))
            .when(!asking, |el| el.child(task).child(state).children(second))
            .when_some(x, |el, x| el.child(x))
            .when_some(progress, |el, fraction| {
                // Along the straight part of the bottom edge: the clip does not follow the
                // round corners.
                el.child(
                    div()
                        .absolute()
                        .left(px(theme.radii.chair))
                        .right(px(theme.radii.chair))
                        .bottom_0()
                        .h(px(s.progress))
                        .child(div().h_full().w(gpui::relative(fraction)).bg(hsla(if over {
                            c.warn
                        } else {
                            c.accent_2
                        }))),
                )
            })
            .id(SharedString::from(format!("chair-tile-{}", job.id)))
            .cursor_pointer()
            // While the cancel question shows, a click on the tile must not open the chat.
            .when_some(
                chat_preview::opens_chat(Some(job)).filter(|_| !asking),
                |el, job_id| {
                    let (room, job_id) = (room.to_owned(), job_id.to_owned());
                    let origin = self.shown_tab();
                    el.on_click(cx.listener(move |this, _, _, cx| {
                        this.open_chat(room.clone(), job_id.clone(), origin, cx);
                    }))
                },
            )
            .tooltip(chat_preview::balloon(
                hover_identity,
                self.chat_recent(room, &job.id, chat_preview::HOVER_MESSAGES),
                theme.clone(),
                self.fonts.ui.clone(),
            ));
        let (raised, hover_bg, line_color, accent, muted) =
            (c.raised, c.hover, c.line, c.accent_2, c.muted);
        self.dock_card(
            key,
            index,
            move |hover| {
                let mix = super::motion::mix;
                card.bg(hsla(mix(raised, hover_bg, hover)))
                    .border_color(hsla(mix(line_color, accent, hover)))
                    .text_color(hsla(mix(muted, ink, hover)))
                    .into_any_element()
            },
            cx,
        )
    }

    /// The bars beside a working chair's name. They move only where repeating animations may run
    /// (`motion::pulsing`), and stand still elsewhere.
    fn waveform(&self, seed: usize, color: Color) -> AnyElement {
        let frame = self.motion_frame.clone();
        let moving = super::motion::pulsing();
        let color = hsla(color);
        // Each bar is 1.65 wide, 3 apart.
        div()
            .id(ElementId::NamedInteger("chair-wave".into(), seed as u64))
            .flex_none()
            .w(px(WAVE_BARS as f32 * 3.0))
            .h(px(WAVE_HEIGHT))
            .child(
                canvas(
                    |_, window, cx| {
                        let start = window.use_keyed_state("start", cx, |_, _| Instant::now());
                        *start.read(cx)
                    },
                    move |bounds, start, window, _| {
                        if bounds.is_empty() || !bounds.intersects(&window.content_mask().bounds) {
                            return;
                        }
                        let now = Instant::now();
                        let elapsed = now.duration_since(start).as_secs_f64();
                        for bar in 0..WAVE_BARS {
                            let i = bar as f32;
                            let seed = seed as f32;
                            let shape = (i * 1.74 + seed).sin() * (i * 0.28 + seed).cos();
                            let mut tall = 3.0 + 14.0 * shape.abs();
                            if moving {
                                tall *= wave_scale(elapsed + f64::from(i) * WAVE_DELAY);
                            }
                            let origin =
                                bounds.origin + point(px(i * 3.0), px((WAVE_HEIGHT - tall) * 0.5));
                            window.paint_quad(
                                fill(
                                    gpui::Bounds {
                                        origin,
                                        size: size(px(1.65), px(tall)),
                                    },
                                    color,
                                )
                                .corner_radii(px(1.0)),
                            );
                        }
                        if moving && window.is_visible() {
                            frame.painted(now + MOTION_FRAME);
                        }
                    },
                )
                .size_full(),
            )
            .into_any_element()
    }

    /// "Cancel this job?" with Cancel job / Keep, in the two lines under the agent's name.
    fn chair_question(&self, room: &Path, job: &JobLine, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let small_button = |id: String, label: &'static str, colour: Color| {
            div()
                .id(SharedString::from(id))
                .flex_none()
                .h(px(s.chair_line_height()))
                .px(px(s.small))
                .flex()
                .items_center()
                .rounded(px(theme.radii.button))
                .border_1()
                .border_color(hsla(c.line))
                .cursor_pointer()
                .text_size(px(s.text_small))
                .text_color(hsla(colour))
                .hover(|style| style.bg(hsla(c.hover)))
                .child(label)
        };
        let (room, id, state) = (room.to_owned(), job.id.clone(), job.state);
        div()
            .flex_none()
            .flex()
            .flex_col()
            .text_size(px(s.text_small))
            .child(
                div()
                    .h(px(s.chair_line_height()))
                    .text_color(hsla(c.text))
                    .child(words::cancel_job_question()),
            )
            .child(
                div()
                    .flex()
                    .gap(px(s.small))
                    .child(
                        small_button(
                            format!("chair-cancel-{id}"),
                            words::cancel_job_button(),
                            c.bad,
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if this.shell.selected() == Some(room.as_path())
                                && let Some(command) = this.chair_prompt.confirm(&id, state)
                            {
                                this.run_job_command(command, &id, cx);
                            }
                            cx.notify();
                        })),
                    )
                    .child(
                        small_button(
                            format!("chair-keep-{}", job.id),
                            words::keep_job_button(),
                            c.text,
                        )
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.chair_prompt.keep();
                            cx.notify();
                        })),
                    ),
            )
    }
}

/// The progress line of a job's record for the hover. It quotes the agent, so Hide content masks
/// it.
fn shown_progress(progress: Option<&str>, hide: bool) -> String {
    match progress {
        Some(text) if hide && !text.is_empty() => MASK.to_owned(),
        Some(text) => text.to_owned(),
        None => String::new(),
    }
}

/// The mockup's `chair` icon (`design.js`, 24 unit box, stroke 1.7) before the title of the dock.
fn chairs_head_glyph(color: gpui::Hsla) -> impl IntoElement {
    const SIZE: f32 = 17.0;
    canvas(
        |_, _, _| (),
        move |bounds, _, window, _| {
            let unit = SIZE / 24.0;
            let o = |x: f32, y: f32| bounds.origin + point(px(x * unit), px(y * unit));
            let width = 1.7 * unit;
            let mut p = gpui::PathBuilder::stroke(px(width)).with_style(gpui::PathStyle::Stroke(
                gpui::StrokeOptions {
                    line_width: width,
                    line_cap: gpui::LineCap::Round,
                    line_join: gpui::LineJoin::Round,
                    miter_limit: 4.0,
                },
            ));
            p.move_to(o(6., 13.));
            p.line_to(o(6., 6.));
            p.curve_to(o(9., 3.), o(6., 3.));
            p.line_to(o(15., 3.));
            p.curve_to(o(18., 6.), o(18., 3.));
            p.line_to(o(18., 13.));
            p.move_to(o(5., 13.));
            p.line_to(o(19., 13.));
            let seat_radius = point(px(2. * unit), px(2. * unit));
            p.arc_to(seat_radius, px(0.), false, true, o(19., 17.));
            p.line_to(o(5., 17.));
            p.arc_to(seat_radius, px(0.), false, true, o(5., 13.));
            p.close();
            p.move_to(o(6., 17.));
            p.line_to(o(6., 21.));
            p.move_to(o(18., 17.));
            p.line_to(o(18., 21.));
            if let Ok(path) = p.build() {
                window.paint_path(path, color);
            }
        },
    )
    .size(px(SIZE))
    .flex_none()
}

/// The mockup's `pulse`, `seconds` into it: it holds at 0.45, rises and holds at full height,
/// then runs backwards (`infinite alternate`).
fn wave_scale(seconds: f64) -> f32 {
    let sweeps = seconds / WAVE_PERIOD;
    let phase = sweeps.fract() as f32;
    let phase = if (sweeps as u64).is_multiple_of(2) {
        phase
    } else {
        1.0 - phase
    };
    let rise = super::motion::bezier(super::motion::EASE_IN_OUT, (phase - 0.25) / 0.45);
    0.45 + 0.55 * rise
}

/// The Chairs card title. Every held chair counts as working, and those waiting for review or
/// testing are named: `sala · 4 chairs · 2 working (1 waiting for leader review, 1 testing)`.
fn chairs_meta(
    name: &str,
    chairs_total: usize,
    chairs_busy: usize,
    testing: usize,
    review: usize,
) -> String {
    let meta = words::chairs_meta(name, chairs_total, chairs_busy);
    let mut phases = Vec::new();
    if review > 0 {
        phases.push(words::chairs_waiting_review(review));
    }
    if testing > 0 {
        phases.push(words::chairs_testing(testing));
    }
    if phases.is_empty() {
        return meta;
    }
    format!("{meta} ({})", phases.join(", "))
}

#[cfg(test)]
mod pane_tests {
    use super::*;

    #[test]
    fn tiles_take_fewer_columns_and_two_model_lines_when_narrow() {
        // Before the first frame, and with room to spare: the mockup's tiles.
        let full = fit(0.0, 0.0, 174.0);
        assert_eq!((full.columns, full.rows, full.compact), (COLUMNS, 4, false));
        let wide = fit(1114.0, 900.0, 174.0);
        assert_eq!((wide.columns, wide.compact), (COLUMNS, false));
        // The center of an 860x590 window.
        let small = fit(558.0, 590.0, 174.0);
        assert_eq!((small.columns, small.rows, small.compact), (3, 2, true));
        assert_eq!(fit(100.0, 590.0, 174.0).columns, 1);
        // A compact tile has one more line, so it is taller.
        assert_eq!((wide.height, small.height), (CARD_HEIGHT, COMPACT_HEIGHT));
    }

    #[test]
    fn five_cards_of_the_reference_window_fill_one_row() {
        // The center of a 1400x900 window.
        let reference = fit(1108.0, 900.0, 174.0);
        assert_eq!((reference.columns, reference.compact), (5, false));
        // With the separator, the title row and the bottom margin, the dock is the mockup's.
        assert_eq!(SEPARATOR + HEAD_HEIGHT + reference.height + 14.0, 162.0);
    }

    #[test]
    fn hide_content_masks_the_progress_of_the_record() {
        assert_eq!(shown_progress(Some("secret"), false), "secret");
        assert_eq!(shown_progress(Some("secret"), true), MASK);
        // Nothing to hide leaves the hover without an activity.
        assert_eq!(shown_progress(Some(""), true), "");
        assert_eq!(shown_progress(None, true), "");
    }

    #[test]
    fn chairs_title_names_how_many_chairs_are_testing() {
        // Without a testing or review chair the title has no suffix.
        assert_eq!(
            chairs_meta("sala", 4, 0, 0, 0),
            "sala · 4 chairs · 0 working"
        );
        assert_eq!(
            chairs_meta("sala", 4, 2, 0, 0),
            "sala · 4 chairs · 2 working"
        );
        assert_eq!(
            chairs_meta("sala", 4, 2, 1, 0),
            "sala · 4 chairs · 2 working (1 testing)"
        );
        assert_eq!(
            chairs_meta("sala", 4, 2, 1, 1),
            "sala · 4 chairs · 2 working (1 waiting for leader review, 1 testing)"
        );
    }
}
