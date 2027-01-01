use super::*;
use gpui::relative;

const OVERLAY_WIDTH: f32 = 900.0;

// The share of the window the dialog may take on each axis.
const OVERLAY_MAX_WIDTH: f32 = 0.92;
const OVERLAY_MAX_HEIGHT: f32 = 0.9;

/// Active nested layers inside Settings that intercept Escape, focus, or backdrop clicks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct SettingsEscapeState {
    pub untrust_confirm: bool,
    pub senior_confirm: bool,
    pub dropdown_open: bool,
    pub editing: bool,
    pub room_filter_focused: bool,
    pub profile_switch_open: bool,
    pub disclosure_open: bool,
}

/// What Escape dismisses inside Settings, strictly one topmost layer at a time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettingsEscapeAction {
    DismissUntrustConfirm,
    DismissSeniorConfirm,
    CloseDropdown,
    CancelEditing,
    LeaveRoomFilter,
    DismissProfileSwitch,
    CloseDisclosure,
    CloseSettings,
}

pub(super) fn resolve_settings_escape(state: SettingsEscapeState) -> SettingsEscapeAction {
    if state.untrust_confirm {
        SettingsEscapeAction::DismissUntrustConfirm
    } else if state.senior_confirm {
        SettingsEscapeAction::DismissSeniorConfirm
    } else if state.dropdown_open {
        SettingsEscapeAction::CloseDropdown
    } else if state.editing {
        SettingsEscapeAction::CancelEditing
    } else if state.room_filter_focused {
        SettingsEscapeAction::LeaveRoomFilter
    } else if state.profile_switch_open {
        SettingsEscapeAction::DismissProfileSwitch
    } else if state.disclosure_open {
        SettingsEscapeAction::CloseDisclosure
    } else {
        SettingsEscapeAction::CloseSettings
    }
}

/// Which focus handle inside Settings owns keyboard focus when Settings is uncovered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettingsFocusTarget {
    UntrustModal,
    SeniorModal,
    DropdownMenu,
    EditingInput,
    Root,
}

pub(super) fn resolve_settings_focus(state: SettingsEscapeState) -> SettingsFocusTarget {
    if state.untrust_confirm {
        SettingsFocusTarget::UntrustModal
    } else if state.senior_confirm {
        SettingsFocusTarget::SeniorModal
    } else if state.dropdown_open {
        SettingsFocusTarget::DropdownMenu
    } else if state.editing {
        SettingsFocusTarget::EditingInput
    } else {
        SettingsFocusTarget::Root
    }
}

/// What clicking the translucent scrim outside the Settings card does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SettingsBackdropAction {
    /// A confirmation modal is open inside Settings; require an explicit choice or Escape.
    Ignore,
    /// A dropdown menu is open inside Settings; close only that dropdown.
    CloseDropdown,
    /// Close the Settings overlay itself.
    CloseSettings,
}

pub(super) fn resolve_settings_backdrop_click(
    state: SettingsEscapeState,
) -> SettingsBackdropAction {
    if state.untrust_confirm || state.senior_confirm {
        SettingsBackdropAction::Ignore
    } else if state.dropdown_open {
        SettingsBackdropAction::CloseDropdown
    } else {
        SettingsBackdropAction::CloseSettings
    }
}

/// Tracks Accounts (Sign in) opening and closing on top of Settings so account state refreshes
/// once Sign in dismisses back into Settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SettingsAccountTransition {
    pub next_login_open: bool,
    pub refresh_accounts: bool,
}

pub(super) fn step_settings_account_transition(
    settings_open: bool,
    login_open: bool,
    was_login_open: bool,
) -> SettingsAccountTransition {
    if !settings_open {
        SettingsAccountTransition {
            next_login_open: false,
            refresh_accounts: false,
        }
    } else if was_login_open && !login_open {
        SettingsAccountTransition {
            next_login_open: false,
            refresh_accounts: true,
        }
    } else {
        SettingsAccountTransition {
            next_login_open: login_open,
            refresh_accounts: false,
        }
    }
}

/// Where `RoomiaApp` sends pending focus when an overlay closes or the view changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::views) enum AppFocusTarget {
    /// Another overlay sits above Settings; leave focus alone until it closes.
    Defer,
    /// Settings is the active overlay; restore focus to its topmost layer.
    SettingsOverlay,
    /// Settings just closed and the underlying view did not change; restore the saved handle.
    SavedFocus,
    /// Use the default active-pane focus chain (chat, jobs diff, project, leader pane).
    DefaultPane,
}

pub(in crate::views) fn resolve_app_focus(
    overlay_above_settings: bool,
    settings_open: bool,
    has_return_focus: bool,
) -> AppFocusTarget {
    if overlay_above_settings {
        AppFocusTarget::Defer
    } else if settings_open {
        AppFocusTarget::SettingsOverlay
    } else if has_return_focus {
        AppFocusTarget::SavedFocus
    } else {
        AppFocusTarget::DefaultPane
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Disclosure {
    Closed,
    Pages,
    File,
}

impl Disclosure {
    fn toggle(self, target: Self) -> Self {
        if self == target { Self::Closed } else { target }
    }
}

/// One top-level tab or a choice in the current page selector.
fn settings_tab(theme: &Theme, id: SharedString, active: bool) -> gpui::Stateful<gpui::Div> {
    let c = &theme.colors;
    div()
        .id(id)
        .focusable()
        .tab_stop(true)
        .focus_visible(|style| style.bg(hsla(c.wash)))
        .h(px(30.))
        .px(px(9.))
        .rounded(px(theme.radii.button))
        .flex()
        .items_center()
        .text_size(px(13.))
        .cursor_pointer()
        .map(|el| {
            if active {
                el.bg(hsla(c.hover)).text_color(hsla(c.ink))
            } else {
                el.text_color(hsla(c.muted))
                    .hover(|style| style.bg(hsla(c.quiet)).text_color(hsla(c.ink)))
            }
        })
}

impl SettingsWindow {
    pub(super) fn toggle_dropdown(
        &mut self,
        which: TopCard,
        has_items: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dropdown.toggle(which, has_items);
        if self.dropdown.open().is_some() {
            // Escape reaches the dropdown, not the row under it.
            self.menu_focus.focus(window, cx);
        } else {
            self.focus_root = true;
        }
        cx.notify();
    }

    pub(super) fn close_dropdown(&mut self, cx: &mut Context<Self>) {
        if self.dropdown.close() {
            self.focus_root = true;
            cx.notify();
        }
    }

    fn room_filter_visible(&self) -> bool {
        self.view.page == Page::Room
            && self.view.sub.is_advanced()
            && matches!(self.room_page, Some(Ok(_)))
    }

    fn escape_state(&self, window: &Window) -> SettingsEscapeState {
        SettingsEscapeState {
            untrust_confirm: self.untrust_confirm.is_some(),
            senior_confirm: self.view.senior.is_some(),
            dropdown_open: self.dropdown.open().is_some(),
            editing: self.view.editing.is_some(),
            room_filter_focused: self.room_filter_visible()
                && self.room_filter_focus.is_focused(window),
            disclosure_open: self.disclosure != Disclosure::Closed,
            profile_switch_open: self.view.sub == SubTab::ProfileFile
                && matches!(self.room_page, Some(Ok(_)))
                && self.view.switch_to.is_some(),
        }
    }

    fn backdrop_click_action(&self, window: &Window) -> SettingsBackdropAction {
        resolve_settings_backdrop_click(self.escape_state(window))
    }

    pub(in crate::views) fn request_focus(&mut self, cx: &mut Context<Self>) {
        self.focus_root = true;
        cx.notify();
    }

    pub(in crate::views) fn set_covered(
        &mut self,
        covered: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.covered = covered;
        self.sync_inner_focus(window, cx);
    }

    fn has_valid_focus(&self, window: &Window, cx: &gpui::App) -> bool {
        let Some(focused) = window.focused(cx) else {
            return false;
        };
        if self.untrust_confirm.is_some() {
            return focused == self.untrust_focus;
        }
        if self.view.senior.is_some() {
            return focused == self.senior_focus;
        }
        if self.dropdown.open().is_some() {
            return focused == self.menu_focus;
        }
        if focused == self.settings_input_focus {
            return self.view.editing.is_some();
        }
        if focused == self.room_filter_focus {
            return self.room_filter_visible();
        }
        focused == self.root_focus || self.root_focus.contains_focused(window, cx)
    }

    fn focus_topmost(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match resolve_settings_focus(self.escape_state(window)) {
            SettingsFocusTarget::UntrustModal => self.untrust_focus.focus(window, cx),
            SettingsFocusTarget::SeniorModal => self.senior_focus.focus(window, cx),
            SettingsFocusTarget::DropdownMenu => self.menu_focus.focus(window, cx),
            SettingsFocusTarget::EditingInput => self.settings_input_focus.focus(window, cx),
            SettingsFocusTarget::Root => self.root_focus.focus(window, cx),
        }
    }

    pub(super) fn sync_inner_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.covered {
            return;
        }
        if self.focus_untrust && self.untrust_confirm.is_some() {
            self.focus_untrust = false;
            self.untrust_focus.focus(window, cx);
            return;
        }
        if self.focus_senior && self.view.senior.is_some() {
            self.focus_senior = false;
            self.senior_focus.focus(window, cx);
            return;
        }
        if self.focus_root {
            self.focus_root = false;
            self.focus_topmost(window, cx);
            return;
        }
        if !self.has_valid_focus(window, cx) {
            self.focus_topmost(window, cx);
        }
    }

    pub(super) fn on_capture_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.covered {
            return;
        }
        let key = &event.keystroke;
        let mods = &key.modifiers;
        let state = self.escape_state(window);
        if key.key == "tab"
            && !mods.control
            && !mods.alt
            && !mods.platform
            && !state.untrust_confirm
            && !state.senior_confirm
            && !state.dropdown_open
            && !state.editing
        {
            if mods.shift {
                window.focus_prev(cx);
            } else {
                window.focus_next(cx);
            }
            cx.stop_propagation();
            return;
        }
        if key.key != "escape" {
            return;
        }
        let action = resolve_settings_escape(state);
        self.apply_escape_action(action, window, cx);
        cx.stop_propagation();
    }

    fn apply_escape_action(
        &mut self,
        action: SettingsEscapeAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            SettingsEscapeAction::DismissUntrustConfirm => {
                self.untrust_confirm = None;
                self.focus_untrust = false;
                self.root_focus.focus(window, cx);
                cx.notify();
            }
            SettingsEscapeAction::DismissSeniorConfirm => {
                if let Some(prompt) = self.view.senior.as_mut() {
                    if prompt.dialog.needs_second_confirmation() {
                        prompt.dialog.confirm_second(false);
                    } else {
                        prompt.dialog.choose(SeniorWithoutSandbox::Cancel);
                    }
                }
                if self.view.senior.as_ref().is_some_and(|prompt| {
                    prompt.dialog.step == Step::Done(SeniorOutcome::Cancelled)
                }) {
                    self.view.senior = None;
                }
                self.focus_senior = false;
                self.root_focus.focus(window, cx);
                cx.notify();
            }
            SettingsEscapeAction::CloseDropdown => {
                self.dropdown.close();
                self.root_focus.focus(window, cx);
                cx.notify();
            }
            SettingsEscapeAction::CancelEditing => {
                self.view.editing = None;
                self.root_focus.focus(window, cx);
                cx.notify();
            }
            SettingsEscapeAction::LeaveRoomFilter => {
                if !self.room_filter.text().is_empty() {
                    self.room_filter = LineInput::new("");
                }
                self.root_focus.focus(window, cx);
                cx.notify();
            }
            SettingsEscapeAction::DismissProfileSwitch => {
                self.view.switch_to = None;
                self.root_focus.focus(window, cx);
                cx.notify();
            }
            SettingsEscapeAction::CloseDisclosure => {
                self.disclosure = Disclosure::Closed;
                self.root_focus.focus(window, cx);
                cx.notify();
            }
            SettingsEscapeAction::CloseSettings => {
                self.close(cx);
            }
        }
    }

    /// Opens Sign in on top of Settings so the user keeps their place and returns here on close.
    fn open_accounts(&mut self, cx: &mut Context<Self>) {
        self.dropdown.close();
        if let Some(main) = self.main.upgrade() {
            main.update(cx, |app, cx| app.open_login(cx));
        }
        cx.notify();
    }

    /// Refreshes account-dependent choosers and pages after Sign in closes back into Settings.
    pub(in crate::views) fn refresh_after_accounts(&mut self, cx: &mut Context<Self>) {
        self.read_known(cx);
        match self.view.page {
            Page::Models => self.read_models_page(false, cx),
            Page::Misc
                if !self.view.busy
                    && self.view.editing.is_none()
                    && self.dropdown.open().is_none()
                    && !matches!(self.view.status, Some(Status::MiscConflict(_))) =>
            {
                self.read_misc(false, cx);
            }
            Page::Room if !self.view.busy => self.read_room_page(false, cx),
            _ => {}
        }
        self.focus_root = true;
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        if let Some(main) = self.main.upgrade() {
            main.update(cx, |app, cx| app.close_settings(cx));
        }
    }

    /// While a dropdown is open: an invisible layer over Settings that closes it on a click
    /// outside the list or on Escape. The list itself is drawn above it.
    pub(super) fn menu_backdrop(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.dropdown.open()?;
        Some(
            div()
                .id("top-menu-backdrop")
                .absolute()
                .inset_0()
                .track_focus(&self.menu_focus)
                .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                    if event.keystroke.key == "escape" {
                        this.close_dropdown(cx);
                        cx.stop_propagation();
                    }
                }))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, _, cx| {
                        this.close_dropdown(cx);
                        cx.stop_propagation();
                    }),
                )
                .occlude()
                .into_any_element(),
        )
    }

    /// Opens a sub-tab, reading what its file needs the way the old page tabs did.
    fn open_sub(&mut self, sub: SubTab, cx: &mut Context<Self>) {
        let old_page = self.view.page;
        let old_misc = self.misc_tab;
        self.disclosure = Disclosure::Closed;
        self.view.show_sub(sub);
        self.dropdown.close();
        self.untrust_confirm = None;
        let page = sub.page();
        if let Some(misc) = sub.misc_tab() {
            self.misc_tab = misc;
        }
        if matches!(page, Page::General | Page::Room) && old_page != page {
            self.read_known(cx);
        }
        if page == Page::Room {
            self.read_room_page(false, cx);
        } else if page == Page::Models && (old_page != page || self.models_ui.catalogs.is_none()) {
            self.read_models_page(false, cx);
        } else if page == Page::Appearance {
            self.refresh_theme_files(cx);
        } else if page == Page::Misc && (old_page != page || old_misc != self.misc_tab) {
            self.read_misc(false, cx);
        }
        cx.notify();
    }

    /// The overlay's content: header with title/close, navigation row, and the open sub-tab.
    pub(super) fn page_view(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let theme = self.theme.clone();
        let s = &theme.sizes;
        let c = &theme.colors;
        let header = div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.small))
            .h(px(53.))
            .px(px(17.))
            .py(px(12.))
            .border_b_1()
            .border_color(hsla(c.line))
            .child(
                div()
                    .flex_none()
                    .text_size(px(17.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.ink))
                    .child(words::window_title()),
            )
            .child(div().flex_1())
            .child(
                quiet_button(&theme, "settings-accounts", words::accounts())
                    .text_size(px(13.))
                    .focusable()
                    .tab_stop(true)
                    .on_click(cx.listener(|this, _, _, cx| this.open_accounts(cx))),
            )
            .child(
                self.icon_button("close-settings", Icon::Close, cx)
                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
            );
        let tab = self.view.tab;
        let sub = self.view.sub;
        let pages_open = self.disclosure == Disclosure::Pages;
        let file_open = self.disclosure == Disclosure::File;
        let selector = div()
            .flex()
            .items_center()
            .flex_wrap()
            .gap(px(4.))
            .px(px(FILE_PAGE_INSET))
            .pt(px(10.))
            .pb(px(4.))
            .child(
                settings_tab(&theme, "settings-selector".into(), pages_open)
                    .text_size(px(17.))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.ink))
                    .child(sub.label())
                    .when(tab.has_strip(), |el| {
                        el.child(if pages_open { " ▴" } else { " ▾" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.disclosure = this.disclosure.toggle(Disclosure::Pages);
                                cx.notify();
                            }))
                    }),
            )
            .child(div().flex_1())
            .when(sub.page() != Page::About, |el| {
                el.child(
                    settings_tab(&theme, "settings-file".into(), file_open)
                        .child(roomia_i18n::t("settings_window.file", "File"))
                        .child(if file_open { " ▴" } else { " ▾" })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.disclosure = this.disclosure.toggle(Disclosure::File);
                            cx.notify();
                        })),
                )
            });
        let choices = pages_open.then(|| {
            div()
                .flex()
                .flex_wrap()
                .gap(px(3.))
                .px(px(FILE_PAGE_INSET))
                .pb(px(6.))
                .children(tab.subs().iter().copied().map(|choice| {
                    let id = SharedString::from(format!("settings-sub-{choice:?}"));
                    settings_tab(&theme, id, choice == sub)
                        .child(choice.label())
                        .on_click(cx.listener(move |this, _, _, cx| this.open_sub(choice, cx)))
                }))
        });
        let navigation = div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(3.))
            .px(px(FILE_PAGE_INSET))
            .pt(px(16.))
            .children(Tab::ALL.into_iter().map(|tab| {
                let id = SharedString::from(format!("settings-page-{}", tab.label()));
                settings_tab(&theme, id, tab == self.view.tab)
                    .child(tab.label())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let sub = this.view.remembered_sub(tab);
                        this.open_sub(sub, cx);
                    }))
            }));
        let body = match self.view.sub.page() {
            Page::General | Page::Appearance => self.file_page(self.view.sub, cx),
            Page::Models => self.models_page(cx),
            Page::Performance => self.performance_page(self.view.sub, cx),
            Page::Room => self.room_page_view(self.view.sub, window, cx),
            Page::Misc => self.misc_page(cx),
            Page::About => self.about_page(cx),
        };
        // One scroll region includes long warnings and the profile controls too.
        div()
            .min_h_0()
            .flex()
            .flex_col()
            .child(header)
            .child(
                div()
                    .id(SharedString::from(format!("settings-content-{sub:?}")))
                    .min_h_0()
                    .overflow_y_scroll()
                    .pb(px(FILE_PAGE_INSET))
                    .child(navigation)
                    .child(selector)
                    .children(choices)
                    .child(body),
            )
            .into_any_element()
    }
}

impl RoomiaApp {
    pub(in crate::views) fn settings_open(&self) -> bool {
        self.settings_overlay.is_some()
    }

    /// The gear in the sidebar: opens Settings as an in-app overlay, or closes it when already
    /// open and uncovered. Saves the currently focused handle so closing restores focus.
    pub(in crate::views) fn toggle_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.settings_overlay.is_some() {
            if !self.has_overlay_above_settings() {
                self.close_settings(cx);
            }
            return;
        }
        let closed_dropdown = self.dropdown.close();
        self.settings_return_focus = if closed_dropdown {
            None
        } else {
            window
                .focused(cx)
                .filter(|handle| handle != &self.menu_focus)
        };
        let room = self.shell.selected().map(Path::to_owned);
        let start = SettingsWindowStart {
            room,
            theme: self.theme.clone(),
            theme_note: self.theme_note.clone(),
            fonts: self.fonts.clone(),
            settings: self.settings.clone(),
            settings_file: self.settings_file.clone(),
            settings_problem: self.settings_problem.clone(),
            hardware: self.hardware.clone(),
            hardware_path: self.hardware_path.clone(),
            auto_status: self.auto_status.clone(),
            theme_path: self.theme_path.clone(),
            theme_overridden: self.theme_overridden,
            file_poll_wake: self.file_poll_wake.clone(),
            presence: self.presence.clone(),
            settings_source: SettingsSource::new(self.settings_path.clone()),
            main: cx.entity().downgrade(),
        };
        let overlay = cx.new(|cx| SettingsWindow::new(start, cx));
        self.settings_overlay = Some(overlay);
        self.settings_login_open = false;
        cx.notify();
    }

    pub(in crate::views) fn close_settings(&mut self, cx: &mut Context<Self>) {
        if self.settings_overlay.take().is_some() {
            self.settings_login_open = false;
            self.focus_pending = true;
            self.file_poll_wake.request();
            cx.notify();
        }
    }

    /// Synchronizes Settings' covered state, inner focus, and account refreshes after Sign in.
    pub(in crate::views) fn sync_settings_overlay(
        &mut self,
        overlay_above_settings: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let transition = step_settings_account_transition(
            self.settings_overlay.is_some(),
            self.login.is_some(),
            self.settings_login_open,
        );
        self.settings_login_open = transition.next_login_open;
        let Some(settings) = self.settings_overlay.clone() else {
            return;
        };
        settings.update(cx, |settings, cx| {
            if transition.refresh_accounts {
                settings.refresh_after_accounts(cx);
            }
            settings.set_covered(overlay_above_settings, window, cx);
        });
    }

    fn on_settings_backdrop_click(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.has_overlay_above_settings() {
            return;
        }
        let Some(settings) = self.settings_overlay.clone() else {
            return;
        };
        match settings.read(cx).backdrop_click_action(window) {
            SettingsBackdropAction::Ignore => {}
            SettingsBackdropAction::CloseDropdown => {
                settings.update(cx, |settings, cx| settings.close_dropdown(cx));
            }
            SettingsBackdropAction::CloseSettings => self.close_settings(cx),
        }
    }

    /// Renders Settings as a centered in-app modal overlay bounded to the usable viewport.
    pub(in crate::views) fn settings_overlay(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let settings = self.settings_overlay.as_ref()?;
        let theme = &self.theme;
        let c = &theme.colors;
        let card = div()
            .id("settings-overlay-card")
            .w(px(OVERLAY_WIDTH))
            .max_w(relative(OVERLAY_MAX_WIDTH))
            .max_h(relative(OVERLAY_MAX_HEIGHT))
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .overflow_hidden()
            .rounded(px(theme.radii.dialog))
            .border_1()
            .border_color(hsla(c.strong))
            .bg(hsla(c.raised))
            .map(|el| card_shadow(el, theme))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(settings.clone());
        Some(
            modal_backdrop(theme, "settings-overlay")
                // As CSS `blur(3px)`: the radius is the Gaussian standard deviation.
                .backdrop_blur(px(3.))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _, window, cx| this.on_settings_backdrop_click(window, cx)),
                )
                .occlude()
                .child(card)
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_and_file_disclosures_are_mutually_exclusive() {
        use Disclosure::*;
        assert_eq!(Closed.toggle(Pages), Pages);
        assert_eq!(Pages.toggle(File), File);
        assert_eq!(File.toggle(Pages), Pages);
        assert_eq!(File.toggle(File), Closed);
        assert_eq!(Pages.toggle(Pages), Closed);
    }

    #[test]
    fn escape_dismisses_only_the_topmost_settings_layer() {
        let mut state = SettingsEscapeState {
            untrust_confirm: true,
            senior_confirm: true,
            dropdown_open: true,
            editing: true,
            room_filter_focused: true,
            profile_switch_open: true,
            disclosure_open: true,
        };
        assert_eq!(
            resolve_settings_escape(state),
            SettingsEscapeAction::DismissUntrustConfirm
        );

        state.untrust_confirm = false;
        assert_eq!(
            resolve_settings_escape(state),
            SettingsEscapeAction::DismissSeniorConfirm
        );

        state.senior_confirm = false;
        assert_eq!(
            resolve_settings_escape(state),
            SettingsEscapeAction::CloseDropdown
        );

        state.dropdown_open = false;
        assert_eq!(
            resolve_settings_escape(state),
            SettingsEscapeAction::CancelEditing
        );

        state.editing = false;
        assert_eq!(
            resolve_settings_escape(state),
            SettingsEscapeAction::LeaveRoomFilter
        );

        state.room_filter_focused = false;
        assert_eq!(
            resolve_settings_escape(state),
            SettingsEscapeAction::DismissProfileSwitch
        );

        state.profile_switch_open = false;
        assert_eq!(
            resolve_settings_escape(state),
            SettingsEscapeAction::CloseDisclosure
        );
        state.disclosure_open = false;
        assert_eq!(
            resolve_settings_escape(state),
            SettingsEscapeAction::CloseSettings
        );
    }

    #[test]
    fn focus_target_follows_the_topmost_active_settings_layer() {
        assert_eq!(
            resolve_settings_focus(SettingsEscapeState {
                untrust_confirm: true,
                senior_confirm: true,
                dropdown_open: true,
                editing: true,
                ..Default::default()
            }),
            SettingsFocusTarget::UntrustModal
        );
        assert_eq!(
            resolve_settings_focus(SettingsEscapeState {
                senior_confirm: true,
                dropdown_open: true,
                editing: true,
                ..Default::default()
            }),
            SettingsFocusTarget::SeniorModal
        );
        assert_eq!(
            resolve_settings_focus(SettingsEscapeState {
                dropdown_open: true,
                editing: true,
                ..Default::default()
            }),
            SettingsFocusTarget::DropdownMenu
        );
        assert_eq!(
            resolve_settings_focus(SettingsEscapeState {
                editing: true,
                ..Default::default()
            }),
            SettingsFocusTarget::EditingInput
        );
        assert_eq!(
            resolve_settings_focus(SettingsEscapeState::default()),
            SettingsFocusTarget::Root
        );
    }

    #[test]
    fn backdrop_click_respects_confirmations_and_dropdowns() {
        assert_eq!(
            resolve_settings_backdrop_click(SettingsEscapeState {
                untrust_confirm: true,
                dropdown_open: true,
                ..Default::default()
            }),
            SettingsBackdropAction::Ignore
        );
        assert_eq!(
            resolve_settings_backdrop_click(SettingsEscapeState {
                senior_confirm: true,
                ..Default::default()
            }),
            SettingsBackdropAction::Ignore
        );
        assert_eq!(
            resolve_settings_backdrop_click(SettingsEscapeState {
                dropdown_open: true,
                ..Default::default()
            }),
            SettingsBackdropAction::CloseDropdown
        );
        assert_eq!(
            resolve_settings_backdrop_click(SettingsEscapeState {
                editing: true,
                room_filter_focused: true,
                profile_switch_open: true,
                ..Default::default()
            }),
            SettingsBackdropAction::CloseSettings
        );
    }

    #[test]
    fn account_dialog_closing_above_settings_triggers_account_refresh() {
        // Login opens on top of Settings.
        let opened = step_settings_account_transition(true, true, false);
        assert_eq!(
            opened,
            SettingsAccountTransition {
                next_login_open: true,
                refresh_accounts: false,
            }
        );

        // Login closes while Settings stays open -> refresh account state once.
        let closed = step_settings_account_transition(true, false, opened.next_login_open);
        assert_eq!(
            closed,
            SettingsAccountTransition {
                next_login_open: false,
                refresh_accounts: true,
            }
        );

        // Subsequent frame does not re-trigger refresh.
        let steady = step_settings_account_transition(true, false, closed.next_login_open);
        assert_eq!(
            steady,
            SettingsAccountTransition {
                next_login_open: false,
                refresh_accounts: false,
            }
        );

        // Login closing when Settings is not open never requests a Settings refresh.
        assert_eq!(
            step_settings_account_transition(false, false, true),
            SettingsAccountTransition {
                next_login_open: false,
                refresh_accounts: false,
            }
        );
    }

    #[test]
    fn app_focus_restoration_defers_under_higher_overlays_and_restores_saved_handle() {
        assert_eq!(resolve_app_focus(true, true, true), AppFocusTarget::Defer);
        assert_eq!(resolve_app_focus(true, false, true), AppFocusTarget::Defer);
        assert_eq!(
            resolve_app_focus(false, true, true),
            AppFocusTarget::SettingsOverlay
        );
        assert_eq!(
            resolve_app_focus(false, false, true),
            AppFocusTarget::SavedFocus
        );
        assert_eq!(
            resolve_app_focus(false, false, false),
            AppFocusTarget::DefaultPane
        );
    }
}
