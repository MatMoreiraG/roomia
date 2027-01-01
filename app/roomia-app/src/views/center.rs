//! Leader workspace with a queue, room panes and the resizable chairs dock.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use gpui::{
    Animation, AnimationExt, AnyElement, BoxShadow, Context, Div, DragMoveEvent, ElementId,
    FocusHandle, FontWeight, IntoElement, KeyDownEvent, MouseButton, ParentElement, Pixels, Render,
    SharedString, Styled, WeakEntity, Window, canvas, deferred, div, ease_in_out, fill, point,
    prelude::*, pulsating_between, px, relative, size,
};

mod chat_preview;

use roomia_core::{cost_summary::tokens, leader_usage::TokenTotals, models::display_name};

use super::{
    MOTION_FRAME, RoomiaApp, Tab, marquee, motion, terminal,
    widgets::{
        Icon, agent_icon as draw_agent_icon, button, card, card_head, chair_glyph, hsla, icon,
        note, pill, tint_dot, wrapped_tip,
    },
};
use crate::{
    state::{
        Details, DetailsChange,
        agent_icon::{self, ChairGlyph},
        chair_dock::ChairDock,
        chair_x,
        dropdown::{MenuRow, TopCard, merge_rows},
        icon_style,
        job_read::JobCommand,
        jobs::{clip_words, duration, plain, state_colors},
        leader::{self, SwitchEvent, SwitchPhase},
        leader_status::{LeaderStatus, Level, Usage},
        merge::{DiffKind, diff_spans},
        panes::{self, Layout, Split},
        plan_label,
        room::{
            Chair, JobLine, JobState, Leader, RoomDetails, chair_job_text, clock, without_checkout,
        },
        settings::ms,
    },
    theme::{Color, Theme},
};

mod chairs;
/// The raised chairs dock: the leader as a strip on top, the rail of chairs on the left and the
/// chosen chair's conversation beside it. The conversation is the chair chat of `views::chat`;
/// the dock's size and keys are in `state::chair_dock`.
mod dock;
mod grid;
mod layout;
mod leader_switch;
mod pane;
mod room_body;
mod top_cards;
pub(super) use grid::RoomPaneDrag;
use pane::{PaneClosePrompt, pane_close_choices};
mod words;

pub(super) struct Center {
    layout: Option<Layout>,
    prefer_saved_focus: bool,
    layout_path: Option<PathBuf>,
    save: Arc<Mutex<LayoutSave>>,
    details: HashMap<PathBuf, Details>,
    busy_elsewhere: Vec<BusyChair>,
    focus: FocusHandle,
    divider_origin: Rc<Cell<Pixels>>,
    pub(super) dock: ChairDock,
    motion: Rc<RefCell<dock::DockMotion>>,
    room_drag_preview: Option<WeakEntity<RoomPaneDrag>>,
    close_prompt: Option<PaneClosePrompt>,
    session_menu: Option<PathBuf>,
}

#[derive(Default)]
struct LayoutSave {
    pending: Option<Layout>,
    writing: bool,
}

#[derive(PartialEq, Eq)]
struct BusyChair {
    room: PathBuf,
    job_id: String,
    number: usize,
    agent: String,
}

impl Center {
    pub(super) fn new(prefer_saved_focus: bool, cx: &mut Context<RoomiaApp>) -> Self {
        let layout_path =
            roomia_core::quota::config_root().map(|config| config.join("layout.toml"));
        // Where older versions kept it.
        let old_path = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or_else(|| {
                std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state"))
            })
            .map(|state| state.join("roomia/layout.toml"));
        Self {
            layout: layout_path
                .as_deref()
                .and_then(|path| panes::load_or_adopt(path, old_path.as_deref())),
            prefer_saved_focus,
            layout_path,
            save: Arc::default(),
            details: HashMap::new(),
            busy_elsewhere: Vec::new(),
            focus: cx.focus_handle(),
            divider_origin: Rc::new(Cell::new(px(0.0))),
            dock: ChairDock::default(),
            motion: Rc::default(),
            room_drag_preview: None,
            close_prompt: None,
            session_menu: None,
        }
    }

    fn commit(&mut self, layout: Layout, cx: &gpui::App) -> bool {
        if self.layout.as_ref() == Some(&layout) {
            return false;
        }
        self.details
            .retain(|room, _| layout.panes.iter().any(|pane| &pane.room == room));
        if layout.panes.is_empty() {
            self.busy_elsewhere.clear();
        }
        if self.close_prompt.as_ref().is_some_and(|prompt| {
            layout.panes.len() < 2 || !layout.panes.iter().any(|pane| pane.room == prompt.room)
        }) {
            self.close_prompt = None;
        }
        self.save_layout(&layout, cx);
        self.session_menu = None;
        self.layout = (!layout.panes.is_empty()).then_some(layout);
        true
    }

    fn save_layout(&self, layout: &Layout, cx: &gpui::App) {
        let Some(path) = self.layout_path.clone() else {
            return;
        };
        let mut save = self.save.lock().unwrap();
        save.pending = Some(layout.clone());
        if save.writing {
            return;
        }
        save.writing = true;
        drop(save);

        // Keep writes ordered and coalesce queued updates during a divider drag.
        let save = self.save.clone();
        cx.background_executor()
            .spawn(async move {
                loop {
                    let layout = {
                        let mut save = save.lock().unwrap();
                        let Some(layout) = save.pending.take() else {
                            save.writing = false;
                            break;
                        };
                        layout
                    };
                    if let Err(error) = panes::save(&path, &layout) {
                        eprintln!("could not save {}: {error}", path.display());
                    }
                }
            })
            .detach();
    }

    /// Whether the pane shows read details, which an unchanged room may keep.
    pub(super) fn has_details(&self, room: &Path) -> bool {
        matches!(self.details.get(room), Some(Details::Ready(_)))
    }

    /// The details last kept for a pane's room.
    pub(super) fn last_details(&self, room: &Path) -> Option<&Details> {
        self.details.get(room)
    }

    pub(super) fn set_details(
        &mut self,
        room: &Path,
        details: Result<RoomDetails, String>,
    ) -> DetailsChange {
        if !self
            .layout
            .as_ref()
            .is_some_and(|layout| layout.panes.iter().any(|pane| pane.room == room))
        {
            return DetailsChange::None;
        }
        let details = Details::after_read(self.details.get(room), details);
        let change = self
            .details
            .get(room)
            .map_or(DetailsChange::Changed, |old| old.change_from(&details));
        if change == DetailsChange::None {
            return change;
        }
        self.details.insert(room.to_owned(), details);
        change
    }
}

impl RoomiaApp {
    /// `conversation` is the chair chat while the chairs are raised (`dock.rs`).
    pub(super) fn leader_view(
        &self,
        conversation: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        // `layout.top_cards`: order and which are shown (`switch_leader` is the pane-head menu).
        let cards: Vec<TopCard> = theme
            .layout
            .top_cards
            .iter()
            .filter_map(|name| match name.as_str() {
                "merge_queue" => Some(TopCard::MergeQueue),
                _ => None,
            })
            .collect();
        let top = (!cards.is_empty()).then(|| {
            div()
                // The queue offsets itself into this padding and adds its own side inset.
                .pt(px(s.gap))
                .mx(px(-(s.small + 1.0)))
                .flex_none()
                .flex()
                .gap(px(s.gap))
                .children(cards.into_iter().map(|card| self.top_card(card, cx)))
        });
        let layout = self.center.layout.as_ref();
        let focused_room = layout
            .and_then(|layout| layout.panes.get(layout.focused))
            .map(|pane| pane.room.as_path());

        // The leader and the chairs, which the grip on the chairs sizes.
        let panes = div()
            .relative()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .on_drag_move(cx.listener(
                move |this, event: &DragMoveEvent<dock::DockDrag>, _, cx| {
                    let changed = this.center.dock.drag_to(
                        f32::from(event.event.position.y),
                        f32::from(event.bounds.origin.y),
                        f32::from(event.bounds.size.height),
                    );
                    // Dragging lowered chairs up raises them.
                    if this.raised_chair().is_none() {
                        this.raise_focused_dock(cx);
                    }
                    if changed {
                        cx.notify();
                    }
                },
            ));
        // A live meeting on screen takes the chairs' place with its participants. A raised chair
        // keeps the dock.
        let menu_visible = self.center.session_menu.as_deref().is_some_and(|room| {
            self.raised_chair().map_or_else(
                || layout.is_some_and(|layout| layout.panes.iter().any(|pane| pane.room == room)),
                |(raised, _)| raised == room,
            )
        });
        let participants = focused_room
            .filter(|_| self.raised_chair().is_none())
            .and_then(|room| self.meeting_participants(room, cx));
        let panes = match participants {
            Some(participants) => panes.child(self.pane_grid(layout, cx)).child(participants),
            None => panes.children(self.dock_panes(layout, focused_room, conversation, cx)),
        };

        div()
            .flex_1()
            .min_h_0()
            .relative()
            .flex()
            .flex_col()
            .px(px(s.page_pad))
            .pb(px(s.gap))
            .bg(hsla(theme.backdrop(theme.colors.base)))
            .track_focus(&self.center.focus)
            .capture_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape"
                    && this.dropdown.open().is_none()
                    && this.center.session_menu.take().is_some()
                {
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                this.pane_shortcut(event, window, cx);
            }))
            .children(
                layout
                    .filter(|layout| !layout.minimized.is_empty())
                    .map(|layout| self.minimized_tabs(layout, cx)),
            )
            .children(top)
            .child(panes)
            .when(menu_visible, |el| {
                // Behind the menu and its nested account and chat popovers.
                el.child(
                    deferred(div().absolute().inset_0().occlude().on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.center.session_menu = None;
                            cx.notify();
                        }),
                    ))
                    .with_priority(0),
                )
            })
    }
}
