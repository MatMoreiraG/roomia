use super::*;

impl RoomiaApp {
    pub(in crate::views) fn select(&mut self, room: PathBuf, cx: &mut Context<Self>) {
        let mut layout = self
            .center
            .layout
            .clone()
            .unwrap_or_else(|| Layout::single(room.clone()));
        if !layout.replace_focused(room.clone()) {
            return;
        }
        if self.center.commit(layout, cx) {
            cx.notify();
        }
        self.select_pane_room(room, Tab::from_setting(&self.settings.startup.tab), cx);
    }

    pub(in crate::views) fn pane_room_paths(&self) -> impl Iterator<Item = &Path> {
        self.center.layout.iter().flat_map(Layout::room_paths)
    }

    pub(in crate::views) fn sync_pane_rooms(
        &mut self,
        moved: &HashMap<PathBuf, Option<PathBuf>>,
        cx: &mut Context<Self>,
    ) {
        if !self.center.prefer_saved_focus {
            self.select_wanted(cx);
        }
        self.retain_pane_rooms(moved, cx);
        // The last-room file predates split panes. Use it when no saved pane survived.
        if self.center.layout.is_some() {
            self.wanted = None;
        } else {
            self.select_wanted(cx);
        }
    }

    fn retain_pane_rooms(
        &mut self,
        moved: &HashMap<PathBuf, Option<PathBuf>>,
        cx: &mut Context<Self>,
    ) {
        let Some(mut layout) = self.center.layout.clone() else {
            return;
        };
        layout.resolve_rooms(|room| moved.get(room).and_then(Clone::clone));
        let exists = |room: &Path| {
            moved.get(room).is_some_and(Option::is_none)
                || self
                    .shell
                    .entries()
                    .iter()
                    .find(|entry| entry.room == room)
                    .map_or_else(|| room.is_dir(), |entry| entry.exists)
        };
        let focused = layout.panes[layout.focused].room.clone();
        layout.retain_rooms(exists);
        // retain_rooms clamps the index, so look up the old focused room after reindexing.
        layout.focus_room(&focused);
        if layout.panes.is_empty()
            && let Some(room) = self.shell.selected().filter(|room| exists(room))
        {
            layout = Layout::single(room.to_owned());
        }
        self.apply_pane_layout(layout, cx);
    }

    pub(super) fn apply_pane_layout(&mut self, layout: Layout, cx: &mut Context<Self>) {
        let room = layout
            .panes
            .get(layout.focused)
            .map(|pane| pane.room.clone());
        if self.center.commit(layout, cx) {
            cx.notify();
        }
        if let Some(room) = room {
            self.select_pane_room(room, self.tab, cx);
        } else {
            self.focus_pending = true;
        }
    }

    pub(super) fn activate_pane_layout(
        &mut self,
        layout: Layout,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_pane_layout(layout, cx);
        self.focus_pending = false;
        self.focus_leader_pane(window, cx);
    }

    pub(super) fn request_close_pane(
        &mut self,
        room: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.center.close_prompt.is_some()
            || self.center.layout.as_ref().is_none_or(|layout| {
                layout.panes.len() < 2 || !layout.panes.iter().any(|pane| pane.room == room)
            })
        {
            return;
        }
        let has_session = self.leader_state(room) == Some(true)
            || matches!(self.pane_details(room), Some(Details::Ready(details)) if !details.existing.is_empty())
            || self
                .shell
                .entries()
                .iter()
                .any(|entry| entry.room == room && !entry.leaders.is_empty());
        if let Some(choices) = pane_close_choices(has_session) {
            self.center.close_prompt = Some(PaneClosePrompt {
                room: room.to_owned(),
                choices,
                ending: false,
                error: None,
            });
            self.focus_pending = false;
            self.center.focus.focus(window, cx);
            cx.notify();
        } else {
            self.close_pane(room, window, cx);
        }
    }

    pub(super) fn dismiss_pane_close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .center
            .close_prompt
            .as_ref()
            .is_some_and(|prompt| !prompt.ending)
        {
            self.center.close_prompt = None;
            self.focus_leader_pane(window, cx);
            cx.notify();
        }
    }

    pub(super) fn confirm_pane_close(
        &mut self,
        end_session: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(prompt) = self
            .center
            .close_prompt
            .as_mut()
            .filter(|prompt| !prompt.ending)
        else {
            return;
        };
        let room = prompt.room.clone();
        if !end_session {
            self.center.close_prompt = None;
            self.close_pane(&room, window, cx);
            return;
        }

        let (pid, wake_generation) = match self.leaders.get(&room).filter(|pane| pane.live()) {
            Some(pane) if pane.pid.is_none() => {
                prompt.error = Some(words::leader_process_unknown().into());
                cx.notify();
                return;
            }
            Some(pane) => (pane.pid, pane.wake_generation),
            None => (None, None),
        };
        prompt.ending = true;
        prompt.error = None;
        // An in-progress handoff must not launch a replacement after this session ends.
        let handoff = self.switching.remove(&room).map(|switch| switch.id);
        let grace = ms(self.settings.leader.end_grace_ms);
        let wake = self.wake.clone();
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let path = room.clone();
            let result = cx
                .background_executor()
                .spawn(async move {
                    let result = leader::end_room_session(&path, pid, handoff.as_deref(), grace);
                    if result.is_ok() {
                        wake.revoke_and_remove(&path, wake_generation);
                    }
                    result
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(prompt) = this.center.close_prompt.as_mut()
                    && prompt.room == room
                    && prompt.ending
                {
                    match result {
                        Ok(()) => {
                            if let Some(pane) = this.leaders.get_mut(&room) {
                                pane.wake_generation = None;
                                pane.wake_pending = false;
                                pane.wake_unavailable = None;
                            }
                            this.wake.set_opencode(&room, None);
                            this.center.close_prompt = None;
                            this.close_pane(&room, window, cx);
                        }
                        Err(error) => {
                            prompt.ending = false;
                            prompt.error = Some(error);
                            cx.notify();
                        }
                    }
                }
            });
        })
        .detach();
    }

    fn close_pane(&mut self, room: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(mut layout) = self.center.layout.clone()
            && let Some(index) = layout.panes.iter().position(|pane| pane.room == room)
            && layout.close(index)
        {
            self.activate_pane_layout(layout, window, cx);
        }
    }

    pub(super) fn minimize_pane(
        &mut self,
        room: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(mut layout) = self.center.layout.clone()
            && let Some(index) = layout.panes.iter().position(|pane| pane.room == room)
            && layout.minimize(index)
        {
            self.activate_pane_layout(layout, window, cx);
        }
    }

    pub(in crate::views) fn select_pane_room(
        &mut self,
        room: PathBuf,
        tab: Tab,
        cx: &mut Context<Self>,
    ) {
        if let Some(previous) = self.shell.selected()
            && previous != room
            && self
                .center
                .layout
                .as_ref()
                .is_some_and(|layout| layout.panes.iter().any(|pane| pane.room == previous))
            && let Some(details @ (Details::Ready(_) | Details::Failed(_))) = self.shell.details()
        {
            self.center
                .details
                .insert(previous.to_owned(), details.clone());
        }
        self.select_room(room, tab, cx);
    }

    pub(in crate::views) fn pane_details(&self, room: &Path) -> Option<&Details> {
        if self.shell.selected() == Some(room) {
            let details = self.shell.details();
            if details == Some(&Details::Loading) {
                self.center.details.get(room).or(details)
            } else {
                details
            }
        } else {
            self.center.details.get(room)
        }
    }

    pub(in crate::views) async fn read_other_panes(
        this: gpui::WeakEntity<Self>,
        cx: &mut gpui::AsyncApp,
    ) {
        let Ok(Some((panes, busy_rooms))) = this.read_with(cx, |app, _| {
            let layout = app.center.layout.as_ref()?;
            if app.shown_tab() != Tab::Leader {
                return None;
            }
            let panes = layout
                .panes
                .iter()
                .filter(|pane| app.shell.selected() != Some(pane.room.as_path()))
                .map(|pane| pane.room.clone())
                .collect::<Vec<_>>();
            let busy_rooms = app
                .shell
                .entries()
                .iter()
                .filter(|entry| entry.exists && entry.chairs_busy > 0)
                .map(|entry| entry.room.clone())
                .collect::<Vec<_>>();
            Some((panes, busy_rooms))
        }) else {
            return;
        };
        for path in panes {
            Self::read_room(this.clone(), path, cx).await;
        }
        let busy = cx
            .background_executor()
            .spawn(async move {
                busy_rooms
                    .into_iter()
                    .flat_map(|room| {
                        // Core's chair numbers are room-local. Keep a foreign seat's actual owner.
                        roomia_core::jobs::statusline_jobs(&room)
                            .into_iter()
                            .filter_map(move |job| {
                                let number = job.chair?;
                                JobState::of(job.status)
                                    .filter(|state| state.holds_chair(job.phase()))?;
                                if job.dismissed.is_some() {
                                    return None;
                                }
                                Some(BusyChair {
                                    room: room.clone(),
                                    job_id: job.id,
                                    number,
                                    agent: job.agent,
                                })
                            })
                    })
                    .collect::<Vec<_>>()
            })
            .await;
        let _ = this.update(cx, |app, cx| {
            if app.center.layout.is_some() && app.center.busy_elsewhere != busy {
                app.center.busy_elsewhere = busy;
                cx.notify();
            }
        });
    }

    /// The rooms of the panes on screen; minimized ones are not.
    pub(in crate::views) fn visible_pane_rooms(&self) -> Vec<PathBuf> {
        self.center
            .layout
            .iter()
            .flat_map(|layout| &layout.panes)
            .map(|pane| pane.room.clone())
            .collect()
    }

    /// The share of the region's width the pane of `room` has.
    pub(in crate::views) fn pane_share(&self, room: &Path) -> f32 {
        self.center
            .layout
            .as_ref()
            .filter(|layout| layout.split == Split::Horizontal)
            .and_then(|layout| {
                let index = layout.panes.iter().position(|pane| pane.room == room)?;
                layout.ratios.get(index).copied()
            })
            .unwrap_or(1.0)
    }

    pub(in crate::views) fn focus_leader_pane(&self, window: &mut Window, cx: &mut Context<Self>) {
        if self.shown_tab() == Tab::Leader && self.center.layout.is_none() {
            window.blur(cx);
            return;
        }
        // The chat view gives the keyboard to its composer.
        if self.shown_tab() == Tab::Leader
            && let Some(room) = self.shell.selected()
            && self.shows_leader_chat(room)
            && self.focus_leader_composer(room, window, cx)
        {
            return;
        }
        // The chat or planning view draws no terminal, so keys must not reach the one behind it.
        if self.shown_tab() == Tab::Leader
            && self
                .shell
                .selected()
                .is_some_and(|room| self.shows_leader_chat(room) || self.shows_planning(room))
        {
            self.center.focus.focus(window, cx);
            return;
        }
        self.focus_selected_terminal(window, cx);
        if self.shown_tab() == Tab::Leader
            && self
                .center
                .layout
                .as_ref()
                .is_some_and(|layout| layout.panes.len() > 1)
            && self
                .shell
                .selected()
                .is_none_or(|room| !self.leaders.contains_key(room))
        {
            self.center.focus.focus(window, cx);
        }
    }

    pub(super) fn pane_shortcut(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = &event.keystroke;
        if self.center.close_prompt.is_some() {
            if key.key == "escape" {
                self.dismiss_pane_close(window, cx);
            }
            cx.stop_propagation();
            return;
        }
        // The raised chairs hide the panes, so their shortcuts wait.
        let raised = self.raised_chair().is_some();
        if self.dock_shortcut(event, window, cx) || raised {
            return;
        }
        let key = &event.keystroke;
        let modifiers = key.modifiers;
        if !modifiers.control
            || modifiers.alt
            || modifiers.shift
            || modifiers.platform
            || modifiers.function
            || event.prefer_character_input
        {
            return;
        }
        let Some(mut layout) = self
            .center
            .layout
            .clone()
            .filter(|layout| layout.panes.len() > 1)
        else {
            return;
        };
        match key.key.as_str() {
            "w" => {
                // Ignore repeats while there are still several panes.
                if !event.is_held {
                    self.request_close_pane(&layout.panes[layout.focused].room, window, cx);
                }
                cx.stop_propagation();
                return;
            }
            "1" => layout.focus(0),
            "2" if layout.panes.len() > 1 => layout.focus(1),
            "3" if layout.panes.len() > 2 => layout.focus(2),
            "4" if layout.panes.len() > 3 => layout.focus(3),
            _ => return,
        }
        self.activate_pane_layout(layout, window, cx);
        cx.stop_propagation();
    }
}
