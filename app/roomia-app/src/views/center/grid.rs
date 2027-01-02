use super::*;

impl RoomiaApp {
    pub(super) fn minimized_tabs(
        &self,
        layout: &Layout,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = &self.theme;
        let c = &theme.colors;
        let s = &theme.sizes;
        let can_restore = layout.panes.len() < panes::MAX_PANES;
        div()
            .id("minimized-panes")
            .flex()
            .flex_none()
            .min_w_0()
            .gap(px(s.tiny))
            .border_b_1()
            .border_color(hsla(c.line))
            .overflow_hidden()
            .overflow_x_scroll()
            .children(layout.minimized.iter().map(|pane| {
                let room = pane.room.clone();
                let name = self.room_name(&room);
                let busy = self
                    .shell
                    .list
                    .position(&room)
                    .is_some_and(|index| self.shell.list.rows[index].working > 0);
                let tip = if can_restore {
                    words::restore_pane(&name)
                } else {
                    words::restore_pane_full(&name)
                };
                div()
                    .id(SharedString::from(format!("minimized-{}", room.display())))
                    .flex()
                    .flex_none()
                    .items_center()
                    .gap(px(s.icon_gap))
                    .px(px(s.pad_small))
                    .py(px(s.tiny))
                    .rounded_t(px(theme.radii.button))
                    .border_t_1()
                    .border_l_1()
                    .border_r_1()
                    .border_color(hsla(c.line))
                    .bg(hsla(c.raised))
                    .text_size(px(s.text_small))
                    .text_color(hsla(if can_restore { c.text } else { c.muted }))
                    .whitespace_nowrap()
                    .tooltip(wrapped_tip(
                        tip.into(),
                        theme.clone(),
                        self.fonts.ui.clone(),
                        s.chair_tooltip_width,
                    ))
                    .when(can_restore, |el| {
                        el.cursor_pointer().hover(|style| style.bg(hsla(c.hover)))
                    })
                    .child(name)
                    .when(busy, |el| {
                        el.child(
                            div()
                                .flex_none()
                                .size(px(s.status_dot))
                                .rounded_full()
                                .bg(hsla(c.warn)),
                        )
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(mut layout) = this.center.layout.clone()
                            && layout.restore(&room)
                        {
                            this.activate_pane_layout(layout, window, cx);
                        }
                    }))
            }))
    }

    pub(super) fn pane_grid(&self, layout: Option<&Layout>, cx: &mut Context<Self>) -> Div {
        let count = layout.map_or(0, |layout| layout.panes.len());
        let split = layout.map_or(Split::Horizontal, |layout| layout.split);
        let thickness = px(self.theme.sizes.small);
        let grid = div()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .flex()
            .when(split == Split::Vertical, |el| el.flex_col());
        let grid = match layout {
            Some(layout) if count > 1 => {
                let mut grid = grid.on_drag_move(cx.listener(
                    move |this, event: &DragMoveEvent<DividerDrag>, _, cx| {
                        let extent = match split {
                            Split::Horizontal => event.bounds.size.width,
                            Split::Vertical => event.bounds.size.height,
                        } - thickness * (count - 1) as f32;
                        let drag = event.drag(cx);
                        let position = match split {
                            Split::Horizontal => event.event.position.x,
                            Split::Vertical => event.event.position.y,
                        };
                        let ratio = drag.initial_ratio
                            + pixel_delta_to_ratio(
                                f32::from(position - drag.origin.get()),
                                extent.into(),
                            );
                        let Some(mut layout) = this.center.layout.clone() else {
                            return;
                        };
                        let divider = drag.index;
                        if drag.split == layout.split
                            && layout.panes.get(divider..divider + 2).is_some_and(|panes| {
                                panes
                                    .iter()
                                    .zip(&drag.rooms)
                                    .all(|(pane, room)| &pane.room == room)
                            })
                        {
                            layout.drag_divider(divider, ratio - layout.ratios[divider]);
                            if this.center.commit(layout, cx) {
                                cx.notify();
                            }
                        }
                    },
                ));
                for (index, (pane, &ratio)) in layout.panes.iter().zip(&layout.ratios).enumerate() {
                    if index > 0 {
                        grid = grid.child(self.pane_divider(layout, index - 1, thickness));
                    }
                    let room = pane.room.clone();
                    grid = grid.child(
                        div()
                            .id(SharedString::from(format!(
                                "leader-pane-{}",
                                room.display()
                            )))
                            .flex_1()
                            .flex_grow(ratio)
                            .min_w_0()
                            .min_h_0()
                            .flex()
                            .flex_col()
                            .child(self.pane(Some(&room), pane::PaneMode::Split, cx)),
                    );
                }
                grid
            }
            _ => grid.child(
                self.pane(
                    layout
                        .and_then(|layout| layout.panes.first())
                        .map(|pane| pane.room.as_path()),
                    pane::PaneMode::Single,
                    cx,
                ),
            ),
        };
        if !cx.has_active_drag()
            || self
                .center
                .room_drag_preview
                .as_ref()
                .and_then(WeakEntity::upgrade)
                .is_none()
        {
            return grid;
        }
        if count == 0 {
            return grid.child(self.pane_drop_target(DropEdge::Left, count, cx));
        }
        grid.children(
            [
                DropEdge::Left,
                DropEdge::Right,
                DropEdge::Top,
                DropEdge::Bottom,
            ]
            .into_iter()
            .filter(|edge| edge.placement(split, count).is_some())
            .map(|edge| self.pane_drop_target(edge, count, cx)),
        )
    }

    fn pane_divider(&self, layout: &Layout, index: usize, thickness: Pixels) -> impl IntoElement {
        let split = layout.split;
        let colors = &self.theme.colors;
        let origin = self.center.divider_origin.clone();
        div()
            .id(("pane-divider", index))
            .flex_none()
            .map(|el| match split {
                Split::Horizontal => el.w(thickness).h_full().cursor_col_resize(),
                Split::Vertical => el.h(thickness).w_full().cursor_row_resize(),
            })
            .flex()
            .items_center()
            .justify_center()
            .child(div().bg(hsla(colors.line)).map(|el| match split {
                Split::Horizontal => el.w(px(1.0)).h_full(),
                Split::Vertical => el.h(px(1.0)).w_full(),
            }))
            .hover(|style| style.bg(hsla(colors.hover)))
            .on_mouse_down(MouseButton::Left, {
                let origin = origin.clone();
                move |event, _, _| {
                    origin.set(match split {
                        Split::Horizontal => event.position.x,
                        Split::Vertical => event.position.y,
                    });
                }
            })
            .on_drag(
                DividerDrag {
                    index,
                    split,
                    rooms: [
                        layout.panes[index].room.clone(),
                        layout.panes[index + 1].room.clone(),
                    ],
                    initial_ratio: layout.ratios[index],
                    origin,
                },
                |_, _, _, cx| cx.new(|_| DividerPreview),
            )
    }

    fn pane_drop_target(&self, edge: DropEdge, count: usize, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let colors = &theme.colors;
        let band = relative(0.35);
        let accent = hsla(colors.accent_2.alpha(theme.opacity.pill_soft));
        let app = cx.weak_entity();
        div()
            .absolute()
            .map(|el| {
                if count == 0 {
                    return el.inset_0();
                }
                match edge {
                    DropEdge::Left => el.left_0().top_0().bottom_0().w(band),
                    DropEdge::Right => el.right_0().top_0().bottom_0().w(band),
                    DropEdge::Top => el.top_0().left_0().right_0().h(band),
                    DropEdge::Bottom => el.bottom_0().left_0().right_0().h(band),
                }
            })
            .flex()
            .items_center()
            .justify_center()
            .child(pill(theme, edge.label(count), colors.text, colors.raised))
            .occlude()
            // GPUI consumes a rejected drop as well. Repaint to remove the zones.
            .capture_any_mouse_up(|_, window, _| window.refresh())
            .can_drop(move |value, _, cx| {
                let Some(drag) = value.downcast_ref::<RoomPaneDrag>() else {
                    return false;
                };
                app.upgrade().is_some_and(|app| {
                    let app = app.read(cx);
                    app.shell
                        .entries()
                        .iter()
                        .any(|entry| entry.room == drag.room && entry.exists)
                        && app.center.layout.as_ref().is_none_or(|layout| {
                            layout.panes.len() < panes::MAX_PANES
                                || layout.panes.iter().any(|pane| pane.room == drag.room)
                        })
                })
            })
            .drag_over::<RoomPaneDrag>(move |style, _, _, _| style.bg(accent))
            .on_drop(cx.listener(move |this, drag: &RoomPaneDrag, _, cx| {
                let mut layout = this
                    .center
                    .layout
                    .clone()
                    .unwrap_or_else(|| Layout::single(drag.room.clone()));
                let Some((split, index)) = edge.placement(layout.split, layout.panes.len()) else {
                    return;
                };
                let already_open = layout.panes.iter().any(|pane| pane.room == drag.room)
                    || layout.is_minimized(&drag.room);
                if layout.open(drag.room.clone(), index) {
                    if !already_open {
                        layout.split = split;
                    }
                    this.apply_pane_layout(layout, cx);
                }
            }))
    }
}

#[derive(Clone, Copy)]
enum DropEdge {
    Left,
    Right,
    Top,
    Bottom,
}

impl DropEdge {
    fn label(self, count: usize) -> &'static str {
        if count == 0 {
            return words::drop_open_room();
        }
        match self {
            Self::Left => words::drop_split_left(),
            Self::Right => words::drop_split_right(),
            Self::Top => words::drop_above(),
            Self::Bottom => words::drop_below(),
        }
    }

    fn placement(self, split: Split, count: usize) -> Option<(Split, usize)> {
        let (axis, index) = match self {
            Self::Left => (Split::Horizontal, 0),
            Self::Right => (Split::Horizontal, count),
            Self::Top => (Split::Vertical, 0),
            Self::Bottom => (Split::Vertical, count),
        };
        (count <= 1 || axis == split).then_some((axis, index))
    }
}

fn pixel_delta_to_ratio(delta: f32, extent: f32) -> f32 {
    if delta.is_finite() && extent.is_finite() && extent > 0.0 {
        delta / extent
    } else {
        0.0
    }
}

struct DividerDrag {
    index: usize,
    split: Split,
    rooms: [PathBuf; 2],
    initial_ratio: f32,
    origin: Rc<Cell<Pixels>>,
}

struct DividerPreview;

impl Render for DividerPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
    }
}

#[derive(Clone)]
pub(in crate::views) struct RoomPaneDrag {
    pub(in crate::views) room: PathBuf,
    pub(in crate::views) label: String,
}

impl Render for RoomPaneDrag {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(root) = window.root::<RoomiaApp>().flatten() else {
            return div().child(self.label.clone());
        };
        let app = root.read(cx);
        let theme = app.theme.clone();
        let font = app.fonts.ui.clone();
        let preview = cx.weak_entity();
        // GPUI owns the preview for the lifetime of the drag. It renders the preview
        // after the root, so register it for the next render.
        if app.center.room_drag_preview.as_ref() != Some(&preview) {
            window.defer(cx, move |_, cx| {
                root.update(cx, |app, cx| {
                    app.center.room_drag_preview = Some(preview);
                    cx.notify();
                });
            });
        }
        div()
            .px(px(theme.sizes.pad_small * 0.75))
            .py(px(theme.sizes.pad_small * 0.25))
            .rounded(px(theme.radii.button))
            .bg(hsla(theme.colors.raised))
            .border_1()
            .border_color(hsla(theme.colors.line))
            .font(font)
            .text_size(px(theme.sizes.text_small))
            .text_color(hsla(theme.colors.text))
            .child(self.label.clone())
    }
}

#[cfg(test)]
mod pane_tests {
    use super::*;

    #[test]
    fn divider_delta_is_relative_to_the_available_extent() {
        assert_eq!(pixel_delta_to_ratio(20.0, 200.0), 0.1);
        assert_eq!(pixel_delta_to_ratio(-20.0, 400.0), -0.05);
        for extent in [0.0, -1.0, f32::NAN, f32::INFINITY] {
            assert_eq!(pixel_delta_to_ratio(20.0, extent), 0.0);
        }
        assert_eq!(pixel_delta_to_ratio(f32::NAN, 200.0), 0.0);
    }

    #[test]
    fn drop_edges_insert_before_or_after_the_existing_panes() {
        use DropEdge::{Bottom, Left, Right, Top};
        use Split::{Horizontal, Vertical};

        for (edge, split, index) in [
            (Left, Horizontal, 0),
            (Right, Horizontal, 1),
            (Top, Vertical, 0),
            (Bottom, Vertical, 1),
        ] {
            assert_eq!(edge.placement(Horizontal, 1), Some((split, index)));
        }
        assert_eq!(Left.placement(Horizontal, 3), Some((Horizontal, 0)));
        assert_eq!(Right.placement(Horizontal, 3), Some((Horizontal, 3)));
        assert_eq!(Top.placement(Vertical, 3), Some((Vertical, 0)));
        assert_eq!(Bottom.placement(Vertical, 3), Some((Vertical, 3)));
        assert_eq!(Top.placement(Horizontal, 3), None);
        assert_eq!(Right.placement(Vertical, 3), None);
    }

    #[test]
    fn drop_labels_describe_opening_or_splitting() {
        use DropEdge::{Bottom, Left, Right, Top};

        for (edge, label) in [
            (Left, "Split left"),
            (Right, "Split right"),
            (Top, "Above"),
            (Bottom, "Below"),
        ] {
            assert_eq!(edge.label(0), "Open room");
            assert_eq!(edge.label(1), label);
        }
    }
}
