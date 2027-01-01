//! The Plugins window, custom imports and installed permission switches.

use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, mpsc::Receiver},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result};
use chrono::Utc;
use gpui::{
    Animation, AnimationExt, AnyElement, Bounds, Context, Div, ElementId, Entity, FocusHandle,
    FontWeight, KeyDownEvent, MouseButton, SharedString, TitlebarOptions, WeakEntity, Window,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions, div,
    ease_in_out, prelude::*, px, size,
};
use roomia_plugin::{install::Paths, manifest::Manifest, market::Channel};

use super::{
    RoomiaApp, plugin_adopt,
    plugin_approval::ApprovalDialog,
    plugin_install,
    plugin_log::ActivityPanel,
    widgets::{
        Fonts, Icon, apply_appearance, button, disabled, focus_ring, hsla, icon, note, pill,
        pressable, tip, toggle_enabled,
    },
};
use crate::{
    state::{
        line_input::{self, LineInput, Outcome},
        plugin_approval::{self, Answer, ApprovalSender, Request},
        plugins::{
            self, AdoptionReview, InstallReview, InstallStep, Market, MarketRow, PermissionRow,
            PluginRows, ProblemKind, Status,
        },
    },
    theme::Theme,
};

mod words {
    use roomia_i18n::t;

    pub fn tab_marketplace() -> &'static str {
        t("plugins.tab_marketplace", "Marketplace")
    }
    pub fn tab_community() -> &'static str {
        t("plugins.tab_community", "Community plugins")
    }
    pub fn tab_mine() -> &'static str {
        t("plugins.tab_mine", "My plugins")
    }
    pub fn community_notice() -> &'static str {
        t(
            "plugins.community_notice",
            "A listing here means the listing rules were met, not that the code is safe. No one at roomia has reviewed this code. It runs in a sandbox, but what you grant it can use.",
        )
    }
    pub fn window_title() -> &'static str {
        t("plugins.window_title", "Plugins")
    }
    pub fn could_not_start(id: &str, error: &str) -> String {
        t("plugins.could_not_start", "Could not start {id}: {error}")
            .replace("{id}", id)
            .replace("{error}", error)
    }
    pub fn worker_stopped() -> &'static str {
        t(
            "plugins.worker_stopped",
            "Plugin worker stopped unexpectedly",
        )
    }
    pub fn installing_context() -> &'static str {
        t("plugins.installing_context", "Installing plugin")
    }
    pub fn close() -> &'static str {
        t("plugins.close", "Close")
    }
    pub fn back() -> &'static str {
        t("plugins.back", "Back")
    }
    pub fn refreshing() -> &'static str {
        t("plugins.refreshing", "Refreshing…")
    }
    pub fn refresh() -> &'static str {
        t("plugins.refresh", "Refresh")
    }
    pub fn revocation_list(problem: &str) -> String {
        t("plugins.revocation_list", "Revocation list: {problem}").replace("{problem}", problem)
    }
    pub fn reading_cached_index() -> &'static str {
        t("plugins.reading_cached_index", "Reading the cached index…")
    }
    pub fn nothing_read_yet() -> &'static str {
        t("plugins.nothing_read_yet", "Nothing was read yet")
    }
    pub fn what_a_plugin_does() -> &'static str {
        t(
            "plugins.what_a_plugin_does",
            "A plugin adds a feature to Roomia. It runs sandboxed, with only the permissions you grant.",
        )
    }
    pub fn import_custom() -> &'static str {
        t("plugins.import_custom", "Import custom plugin")
    }
    pub fn downloading() -> &'static str {
        t("plugins.downloading", "Downloading...")
    }
    pub fn installing() -> &'static str {
        t("plugins.installing", "Installing...")
    }
    pub fn paste_url() -> &'static str {
        t("plugins.paste_url", "Paste custom plugin URL")
    }
    pub fn revoked_grants_error(error: &str) -> String {
        t(
            "plugins.revoked_grants_error",
            "Could not remove the grants of revoked plugins: {error}",
        )
        .replace("{error}", error)
    }
    pub fn renew_leases_error(error: &str) -> String {
        t(
            "plugins.renew_leases_error",
            "Could not renew the plugin permission leases: {error}",
        )
        .replace("{error}", error)
    }
    pub fn broken_plugin(id: &str, reason: &str) -> String {
        t("plugins.broken_plugin", "{id} cannot be read: {reason}")
            .replace("{id}", id)
            .replace("{reason}", reason)
    }
    pub fn reading_plugins() -> &'static str {
        t("plugins.reading_plugins", "Reading plugins…")
    }
    pub fn no_installed() -> &'static str {
        t("plugins.no_installed", "No installed plugins")
    }
    pub fn running() -> &'static str {
        t("plugins.running", "Running…")
    }
    pub fn run() -> &'static str {
        t("plugins.run", "Run")
    }
    pub fn activity() -> &'static str {
        t("plugins.activity", "Activity")
    }
    pub fn lease_expired() -> &'static str {
        t("plugins.lease_expired", "Permission lease expired")
    }
    pub fn net_scope(hosts: &str, rpm: u64, mb: u64) -> String {
        t(
            "plugins.net_scope",
            "Requested HTTPS scope · {hosts} · {rpm} requests/min · {mb} MiB/day",
        )
        .replace("{hosts}", hosts)
        .replace("{rpm}", &rpm.to_string())
        .replace("{mb}", &mb.to_string())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Marketplace,
    Community,
    Mine,
}

impl Tab {
    const ALL: [Self; 3] = [Self::Marketplace, Self::Community, Self::Mine];

    fn id(self) -> &'static str {
        match self {
            Self::Marketplace => "Marketplace",
            Self::Community => "Community plugins",
            Self::Mine => "My plugins",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Marketplace => words::tab_marketplace(),
            Self::Community => words::tab_community(),
            Self::Mine => words::tab_mine(),
        }
    }
}

fn channel_name(channel: Channel) -> &'static str {
    match channel {
        Channel::Verified => "verified",
        Channel::Community => "community",
    }
}

#[derive(Default)]
enum Import {
    #[default]
    Idle,
    Downloading,
    Review(Box<InstallReview>),
    Installing,
    /// The origin changed: the adoption dialog waits for Confirm or Cancel.
    Adopt(Box<AdoptionReview>),
}

/// What a background install left for the window to show.
enum Installed {
    /// Installed; the rows are read after the install.
    Rows(Result<PluginRows>),
    /// The origin changed; the user confirms the adoption next.
    Adopt(Box<AdoptionReview>),
}

/// Active nested layers inside the Plugins window that govern Escape and keyboard focus.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PluginsLayerState {
    busy_import: bool,
    adopt_open: bool,
    review_open: bool,
    import_open: bool,
    activity_open: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PluginsEscapeAction {
    Ignore,
    CancelAdopt,
    CancelReview,
    CloseImport,
    CloseActivity,
    CloseWindow,
}

fn resolve_plugins_escape(state: PluginsLayerState) -> PluginsEscapeAction {
    if state.busy_import {
        PluginsEscapeAction::Ignore
    } else if state.adopt_open {
        PluginsEscapeAction::CancelAdopt
    } else if state.review_open {
        PluginsEscapeAction::CancelReview
    } else if state.import_open {
        PluginsEscapeAction::CloseImport
    } else if state.activity_open {
        PluginsEscapeAction::CloseActivity
    } else {
        PluginsEscapeAction::CloseWindow
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PluginsFocusTarget {
    InstallModal,
    ImportUrl,
    Root,
}

fn resolve_plugins_focus(state: PluginsLayerState) -> PluginsFocusTarget {
    if state.adopt_open || state.review_open {
        PluginsFocusTarget::InstallModal
    } else if state.import_open && !state.busy_import {
        PluginsFocusTarget::ImportUrl
    } else {
        PluginsFocusTarget::Root
    }
}

/// One tab in the Plugins navigation bar, matching the Settings tab strip.
fn plugins_tab(theme: &Theme, id: &'static str, active: bool) -> gpui::Stateful<Div> {
    let c = &theme.colors;
    div()
        .id(id)
        .h(px(theme.sizes.row_height))
        .px(px(9.))
        .rounded(px(theme.radii.button))
        .flex()
        .items_center()
        .text_size(px(13.))
        .cursor_pointer()
        .focus_visible(|style| style.shadow(vec![focus_ring(theme)]))
        .map(|el| {
            if active {
                el.bg(hsla(c.hover)).text_color(hsla(c.ink))
            } else {
                el.text_color(hsla(c.muted))
                    .hover(|style| style.bg(hsla(c.quiet)).text_color(hsla(c.ink)))
            }
        })
}

impl RoomiaApp {
    pub(super) fn open_plugins(&mut self, cx: &mut Context<Self>) {
        self.dropdown.close();
        if let Some(handle) = self.plugins_window
            && handle
                .update(cx, |plugins, window, cx| {
                    window.activate_window();
                    plugins.focus_pending = true;
                    if plugins.tab == Tab::Mine {
                        plugins.refresh(cx);
                    }
                    cx.notify();
                })
                .is_ok()
        {
            return;
        }
        let theme = self.theme.clone();
        let fonts = self.fonts.clone();
        let main = cx.entity().downgrade();
        let s = &theme.sizes;
        let bounds = Bounds::centered(
            None,
            size(px(s.plugins_window_width), px(s.plugins_window_height)),
            cx,
        );
        let opened = cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(
                    px(s.plugins_window_min_width),
                    px(s.plugins_window_min_height),
                )),
                titlebar: Some(TitlebarOptions {
                    title: Some(words::window_title().into()),
                    ..Default::default()
                }),
                kind: WindowKind::Floating,
                app_id: Some("roomia-plugins".into()),
                ..Default::default()
            },
            move |window, cx| {
                let plugins = cx.new(|cx| PluginsWindow::new(main, theme, fonts, cx));
                let weak = plugins.downgrade();
                window.on_window_should_close(cx, move |_, cx| {
                    let _ = weak.update(cx, |plugins, cx| plugins.close_approval(cx));
                    true
                });
                plugins
            },
        );
        cx.spawn(async move |this, cx| {
            let opened = opened.await;
            this.update(cx, |this, cx| {
                this.plugins_window = match opened {
                    Ok(handle) => Some(handle),
                    Err(error) => {
                        eprintln!("could not open the Plugins window: {error:#}");
                        None
                    }
                };
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

pub(super) struct PluginsWindow {
    main: WeakEntity<RoomiaApp>,
    theme: Arc<Theme>,
    fonts: Fonts,
    applied_appearance: Option<WindowBackgroundAppearance>,
    tab: Tab,
    activity: Option<Entity<ActivityPanel>>,
    rows: PluginRows,
    busy: bool,
    error: Option<String>,
    market: Market,
    market_refreshing: bool,
    /// Why the market folder could not be used at all.
    market_error: Option<String>,
    /// Installed plugins that the last refresh quarantined, each with the signed reason.
    quarantined: Vec<(String, String)>,
    quarantine_error: Option<String>,
    renew_error: Option<String>,
    import_open: bool,
    import: Import,
    import_error: Option<String>,
    import_moves: u64,
    import_moved_at: Option<Instant>,
    url: LineInput,
    root_focus: FocusHandle,
    focus_pending: bool,
    url_focus: FocusHandle,
    install_focus: FocusHandle,
    running: BTreeMap<String, JoinHandle<Result<()>>>,
    approval_sender: ApprovalSender,
    approval_requests: Receiver<Request>,
    approval_dialog: Option<WindowHandle<ApprovalDialog>>,
}

impl PluginsWindow {
    fn new(
        main: WeakEntity<RoomiaApp>,
        theme: Arc<Theme>,
        fonts: Fonts,
        cx: &mut Context<Self>,
    ) -> Self {
        let (approval_sender, approval_requests) = plugin_approval::channel();
        let mut window = Self {
            main,
            theme,
            fonts,
            applied_appearance: None,
            tab: Tab::Marketplace,
            activity: None,
            rows: PluginRows::default(),
            busy: false,
            error: None,
            market: Market::pending(),
            market_refreshing: false,
            market_error: None,
            quarantined: Vec::new(),
            quarantine_error: None,
            renew_error: None,
            import_open: false,
            import: Import::Idle,
            import_error: None,
            import_moves: 0,
            import_moved_at: None,
            url: LineInput::default(),
            root_focus: cx.focus_handle(),
            focus_pending: true,
            url_focus: cx.focus_handle(),
            install_focus: cx.focus_handle(),
            running: BTreeMap::new(),
            approval_sender,
            approval_requests,
            approval_dialog: None,
        };
        window.refresh_market(cx);
        window
    }

    /// Read the cached feeds, then fetch them, both on the background executor. The first call
    /// (window open) reads the cache first so the rows show while the network is slow.
    fn refresh_market(&mut self, cx: &mut Context<Self>) {
        if self.market_refreshing {
            return;
        }
        self.market_refreshing = true;
        self.market_error = None;
        let preload = self.market.is_pending();
        cx.notify();
        cx.spawn(async move |this, cx| {
            if preload {
                let cached = cx
                    .background_executor()
                    .spawn(async { plugins::read_user_market() })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    match cached {
                        Ok(market) => this.market = market,
                        Err(error) => this.market_error = Some(format!("{error:#}")),
                    }
                    cx.notify();
                });
            }
            let done = cx
                .background_executor()
                .spawn(async { plugins::refresh_user_market(Utc::now()) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.market_refreshing = false;
                match done {
                    Ok((refreshed, rows)) => {
                        let mut market = refreshed.market;
                        market.keep_refreshed(&this.market);
                        this.market = market;
                        this.quarantined = refreshed.quarantined;
                        this.quarantine_error = refreshed.quarantine_error;
                        this.renew_error = refreshed.renew_error;
                        // The grants of a quarantined plugin and the leases changed on disk.
                        if let Ok(rows) = rows {
                            this.rows = rows;
                        }
                    }
                    Err(error) => this.market_error = Some(format!("{error:#}")),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn run_plugin(&mut self, id: &str, window: &Window, cx: &mut Context<Self>) {
        if self.running.contains_key(id) {
            return;
        }
        let Ok((room, roomia)) = self.main.read_with(cx, |app, _| {
            (
                app.shell.selected().map(Path::to_owned),
                app.roomia.as_ref().ok().cloned(),
            )
        }) else {
            return;
        };
        let requests = self.approval_sender.clone();
        let plugin = id.to_owned();
        let run = thread::Builder::new()
            .name("roomia-app-plugin".into())
            .spawn(move || {
                plugins::run_installed(&plugin, room.as_deref(), roomia.as_deref(), requests)
            });
        self.error = None;
        match run {
            Ok(worker) => {
                let start_watcher = self.running.is_empty() && self.approval_dialog.is_none();
                self.running.insert(id.to_owned(), worker);
                if start_watcher {
                    self.watch_runs(window, cx);
                }
            }
            Err(error) => self.error = Some(words::could_not_start(id, &error.to_string())),
        }
        cx.notify();
    }

    fn watch_runs(&self, window: &Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            loop {
                let Ok(true) = this.update_in(cx, |plugins, _, cx| {
                    plugins.show_next_approval(cx);
                    let finished: Vec<_> = plugins
                        .running
                        .iter()
                        .filter(|(_, worker)| worker.is_finished())
                        .map(|(id, _)| id.clone())
                        .collect();
                    for id in finished {
                        if let Some(worker) = plugins.running.remove(&id) {
                            let result = worker.join().unwrap_or_else(|_| {
                                Err(anyhow::anyhow!("{}", words::worker_stopped()))
                            });
                            if let Err(error) = result {
                                plugins.error = Some(format!("{id}: {error:#}"));
                                // A plugin that kept crashing has lost its grants on disk.
                                plugins.reload_rows(cx);
                            }
                            cx.notify();
                        }
                    }
                    !plugins.running.is_empty() || plugins.approval_dialog.is_some()
                }) else {
                    break;
                };
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
            }
        })
        .detach();
    }

    fn show_next_approval(&mut self, cx: &mut Context<Self>) {
        if self
            .approval_dialog
            .is_some_and(|dialog| dialog.read(cx).is_ok())
        {
            return;
        }
        self.approval_dialog = None;
        while let Ok(request) = self.approval_requests.try_recv() {
            if request.remaining().is_zero() {
                continue;
            }
            let opened = ApprovalDialog::open(request, self.theme.clone(), self.fonts.clone(), cx);
            cx.spawn(async move |this, cx| {
                let opened = opened.await;
                this.update(cx, |this, cx| match opened {
                    Ok(dialog) => this.approval_dialog = Some(dialog),
                    Err(_) => this.show_next_approval(cx),
                })
                .ok();
            })
            .detach();
            break;
        }
    }

    fn close_approval(&mut self, cx: &mut Context<Self>) {
        if let Some(dialog) = self.approval_dialog.take() {
            let _ = dialog.update(cx, |dialog, window, _| dialog.dismiss(Answer::Deny, window));
        }
    }

    pub(super) fn sync_theme(&mut self, theme: Arc<Theme>, fonts: Fonts, cx: &mut Context<Self>) {
        if let Some(activity) = &self.activity {
            activity.update(cx, |activity, cx| activity.sync_theme(theme.clone(), cx));
        }
        self.theme = theme;
        self.fonts = fonts;
        cx.notify();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        self.update_rows(|_| Ok(()), cx);
    }

    /// Read the rows again without clearing the error on show, unlike `refresh`.
    fn reload_rows(&self, cx: &mut Context<Self>) {
        let read = cx
            .background_executor()
            .spawn(async { plugins::read_rows(&Paths::user()?, Utc::now()) });
        cx.spawn(async move |this, cx| {
            if let Ok(rows) = read.await {
                let _ = this.update(cx, |plugins, cx| {
                    plugins.rows = rows;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn update_rows(
        &mut self,
        change: impl FnOnce(&Paths) -> Result<()> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.error = None;
        cx.notify();
        let read = cx.background_executor().spawn(async move {
            let paths = Paths::user()?;
            let changed = change(&paths);
            let rows = plugins::read_rows(&paths, Utc::now());
            let (rows, error) = match rows {
                Ok(rows) => (rows, changed.err()),
                Err(error) => (PluginRows::default(), Some(changed.err().unwrap_or(error))),
            };
            Ok::<_, anyhow::Error>((rows, error))
        });
        cx.spawn(async move |this, cx| {
            let result = read.await;
            let _ = this.update(cx, |plugins, cx| {
                let (rows, error) =
                    result.unwrap_or_else(|error| (PluginRows::default(), Some(error)));
                plugins.rows = rows;
                plugins.error = error.map(|error| format!("{error:#}"));
                plugins.busy = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn layer_state(&self) -> PluginsLayerState {
        let busy_import = matches!(self.import, Import::Downloading | Import::Installing)
            || (matches!(self.import, Import::Adopt(_)) && self.busy);
        PluginsLayerState {
            busy_import,
            adopt_open: matches!(self.import, Import::Adopt(_)),
            review_open: matches!(self.import, Import::Review(_)),
            import_open: self.import_open && self.tab == Tab::Community,
            activity_open: self.tab == Tab::Mine && self.activity.is_some(),
        }
    }

    fn focus_topmost(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match resolve_plugins_focus(self.layer_state()) {
            PluginsFocusTarget::InstallModal => self.install_focus.focus(window, cx),
            PluginsFocusTarget::ImportUrl => self.url_focus.focus(window, cx),
            PluginsFocusTarget::Root => self.root_focus.focus(window, cx),
        }
    }

    fn sync_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.focus_pending {
            self.focus_pending = false;
            self.focus_topmost(window, cx);
            return;
        }
        if window.focused(cx).is_none() {
            self.focus_topmost(window, cx);
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key != "escape" {
            return;
        }
        cx.stop_propagation();
        match resolve_plugins_escape(self.layer_state()) {
            PluginsEscapeAction::Ignore => {}
            PluginsEscapeAction::CancelAdopt => self.cancel_adoption(window, cx),
            PluginsEscapeAction::CancelReview => self.cancel_install(window, cx),
            PluginsEscapeAction::CloseImport => self.toggle_import(window, cx),
            PluginsEscapeAction::CloseActivity => {
                self.activity = None;
                self.root_focus.focus(window, cx);
                cx.notify();
            }
            PluginsEscapeAction::CloseWindow => {
                self.close_approval(cx);
                window.remove_window();
            }
        }
    }

    fn toggle_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.import, Import::Idle) {
            return;
        }
        self.import_open = !self.import_open;
        self.import_moves += 1;
        self.import_moved_at = Some(Instant::now());
        if self.import_open {
            self.import_error = None;
            self.url_focus.focus(window, cx);
        } else {
            self.root_focus.focus(window, cx);
        }
        cx.notify();
    }

    fn url_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        if !matches!(self.import, Import::Idle) {
            return;
        }
        self.import_error = None;
        let key = &event.keystroke;
        if key.key == "v" && (key.modifiers.control || key.modifiers.platform) {
            if let Some(text) = cx
                .read_clipboard(gpui::ClipboardKind::Standard)
                .and_then(|item| item.text())
            {
                let line = text.lines().find(|line| !line.trim().is_empty());
                self.url = LineInput::new(line.unwrap_or_default().trim());
            }
        } else {
            let typed = line_input::typed(
                key.key_char.as_deref(),
                key.modifiers.control,
                key.modifiers.platform,
            );
            match self.url.key(&key.key, typed) {
                Outcome::Edited => {}
                Outcome::Submit => self.download_plugin(window, cx),
                Outcome::Cancel => self.toggle_import(window, cx),
            }
        }
        cx.notify();
    }

    fn download_plugin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.import_open || !matches!(self.import, Import::Idle) {
            return;
        }
        let url = self.url.text();
        self.import = Import::Downloading;
        self.import_error = None;
        cx.notify();
        let download = cx
            .background_executor()
            .spawn(async move { InstallReview::download(url.trim()) });
        cx.spawn_in(window, async move |this, cx| {
            let result = download.await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(review) => {
                        this.import = Import::Review(Box::new(review));
                        this.install_focus.focus(window, cx);
                    }
                    Err(error) => this.show_import_error(error, window, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn show_import_error(
        &mut self,
        error: anyhow::Error,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.import = Import::Idle;
        self.import_error = Some(format!("{error:#}"));
        self.tab = Tab::Community;
        self.url_focus.focus(window, cx);
    }

    pub(super) fn toggle_install_permission(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Import::Review(review) = &mut self.import
            && let Some(row) = review.permissions.get_mut(index)
            && row.unavailable.is_none()
        {
            row.granted = !row.granted;
            cx.notify();
        }
    }

    pub(super) fn cancel_install(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.import, Import::Review(_)) {
            return;
        }
        if let Import::Review(review) = std::mem::take(&mut self.import) {
            // Dropping the package removes its temporary directory.
            cx.background_executor()
                .spawn(async move { drop(review) })
                .detach();
            self.tab = Tab::Community;
            self.url_focus.focus(window, cx);
            cx.notify();
        }
    }

    pub(super) fn install_plugin(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || !matches!(self.import, Import::Review(_)) {
            return;
        }
        let Import::Review(review) = std::mem::replace(&mut self.import, Import::Installing) else {
            unreachable!();
        };
        self.tab = Tab::Community;
        self.busy = true;
        self.root_focus.focus(window, cx);
        cx.notify();
        let install = cx.background_executor().spawn(async move {
            plugins::require_person()?;
            let paths = Paths::user()?;
            let step = review
                .install(&paths)
                .context(words::installing_context())?;
            Ok::<_, anyhow::Error>(match step {
                InstallStep::Installed => Installed::Rows(plugins::read_rows(&paths, Utc::now())),
                InstallStep::Adopt(adoption) => Installed::Adopt(adoption),
            })
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = install.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(Installed::Rows(rows)) => this.installed(rows),
                    Ok(Installed::Adopt(adoption)) => this.show_adoption(adoption, window, cx),
                    Err(error) => this.show_import_error(error, window, cx),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The plugin is installed: close the import and show the installed plugins.
    fn installed(&mut self, rows: Result<PluginRows>) {
        self.import = Import::Idle;
        self.import_open = false;
        self.import_moved_at = None;
        self.url = LineInput::default();
        self.tab = Tab::Mine;
        self.focus_pending = true;
        let (rows, error) = match rows {
            Ok(rows) => (rows, None),
            Err(error) => (PluginRows::default(), Some(format!("{error:#}"))),
        };
        self.rows = rows;
        self.error = error;
    }

    /// The install stopped at an origin change: the adoption dialog takes over the review.
    fn show_adoption(
        &mut self,
        adoption: Box<AdoptionReview>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.import = Import::Adopt(adoption);
        self.import_error = None;
        self.install_focus.focus(window, cx);
    }

    /// Confirm in the adoption dialog: run the core's adoption off the UI thread with the
    /// permissions the dialog holds. A failure stays in the dialog.
    pub(super) fn confirm_adoption(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        let Import::Adopt(review) = &mut self.import else {
            return;
        };
        let Some((adoption, permissions)) = review.take_for_adoption() else {
            return;
        };
        self.busy = true;
        self.root_focus.focus(window, cx);
        cx.notify();
        let adopt = cx.background_executor().spawn(async move {
            plugins::require_person()?;
            let paths = Paths::user()?;
            plugins::confirm_adoption(adoption, &paths, &permissions)?;
            Ok::<_, anyhow::Error>(plugins::read_rows(&paths, Utc::now()))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = adopt.await;
            let _ = this.update_in(cx, |this, _window, cx| {
                this.busy = false;
                match result {
                    Ok(rows) => this.installed(rows),
                    Err(error) => {
                        if let Import::Adopt(review) = &mut this.import {
                            review.error = Some(format!("{error:#}"));
                        }
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Cancel or Escape in the adoption dialog. Nothing was written, so dropping the adoption
    /// only removes its temporary copy. Ignored while the adoption runs.
    pub(super) fn cancel_adoption(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy || !matches!(self.import, Import::Adopt(_)) {
            return;
        }
        if let Import::Adopt(review) = std::mem::take(&mut self.import) {
            cx.background_executor()
                .spawn(async move { drop(review) })
                .detach();
            self.tab = Tab::Community;
            self.url_focus.focus(window, cx);
            cx.notify();
        }
    }

    /// A permission switch in the adoption dialog. Dangerous ones start off and are only
    /// switched on here, by the user.
    pub(super) fn toggle_adoption_permission(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Import::Adopt(review) = &mut self.import
            && review.can_confirm()
            && let Some(item) = review.permissions.get_mut(index)
            && item.row.unavailable.is_none()
        {
            item.row.granted = !item.row.granted;
            cx.notify();
        }
    }

    fn header(&self, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let close = pressable(
            div()
                .id("close-plugins")
                .flex()
                .flex_none()
                .size(px(s.button))
                .rounded(px(theme.radii.button))
                .items_center()
                .justify_center(),
            theme,
            theme.radii.button,
        )
        .tooltip(tip(
            words::close().into(),
            self.theme.clone(),
            self.fonts.ui.clone(),
        ))
        .child(icon(Icon::Close, s.icon, c.faint))
        .on_click(cx.listener(|this, _, window, cx| {
            this.close_approval(cx);
            window.remove_window();
        }));
        div()
            .h(px(s.bar_height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.small))
            .px(px(s.pad))
            .bg(hsla(theme.backdrop(c.bar)))
            .border_b_1()
            .border_color(hsla(c.line))
            .child(icon(Icon::Plug, s.icon, c.muted))
            .child(
                div()
                    .flex_none()
                    .text_size(px(s.text_title))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(hsla(c.ink))
                    .child(words::window_title()),
            )
            .child(div().flex_1())
            .child(close)
    }

    fn tabs(&self, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .h(px(s.bar_height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(3.))
            .px(px(s.pad_small))
            .bg(hsla(theme.backdrop(c.bar)))
            .border_b_1()
            .border_color(hsla(c.line))
            .children(Tab::ALL.map(|tab| {
                plugins_tab(theme, tab.id(), tab == self.tab)
                    .child(tab.label())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if (this.tab == tab && this.activity.is_none())
                            || matches!(this.import, Import::Installing)
                        {
                            return;
                        }
                        this.import_moved_at = None;
                        this.tab = tab;
                        this.activity = None;
                        if tab == Tab::Mine {
                            this.refresh(cx);
                        }
                        this.root_focus.focus(window, cx);
                        cx.notify();
                    }))
            }))
    }

    /// One feed: the pinned toolbar on top, optional collapsible import bar, and the bounded
    /// scrolling list below so actions remain reachable regardless of list length.
    fn market_tab(
        &self,
        id: &'static str,
        channel: Channel,
        import_panel: Option<AnyElement>,
        cx: &mut Context<Self>,
    ) -> Div {
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(self.market_bar(channel, cx))
            .children(import_panel)
            .child(
                div()
                    .id(id)
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(self.market_list(channel, cx)),
            )
    }

    fn market_bar(&self, channel: Channel, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let refreshing = self.market_refreshing;
        let community = channel == Channel::Community;
        let can_toggle_import = matches!(self.import, Import::Idle);
        div()
            .flex_none()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .py(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line_soft))
            .child(
                div()
                    .flex_1()
                    .min_w(px(140.))
                    .truncate()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(self.market.listing(channel).refresh_line(refreshing)),
            )
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(s.small))
                    .child(
                        button(
                            theme,
                            SharedString::from(format!("refresh-{}", channel_name(channel))),
                            if refreshing {
                                words::refreshing()
                            } else {
                                words::refresh()
                            },
                            false,
                        )
                        .text_size(px(s.text_small))
                        .when(refreshing, |el| disabled(el, theme, false))
                        .when(!refreshing, |el| {
                            el.on_click(cx.listener(|this, _, _, cx| this.refresh_market(cx)))
                        }),
                    )
                    .when(community, |el| {
                        let primary = !self.import_open;
                        el.child(
                            button(
                                theme,
                                "toggle-custom-import",
                                words::import_custom(),
                                primary,
                            )
                            .text_size(px(s.text_small))
                            .when(!can_toggle_import, |el| disabled(el, theme, primary))
                            .when(can_toggle_import, |el| {
                                el.on_click(
                                    cx.listener(|this, _, window, cx| {
                                        this.toggle_import(window, cx)
                                    }),
                                )
                            }),
                        )
                    }),
            )
    }

    fn market_list(&self, channel: Channel, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let listing = self.market.listing(channel);
        let status = listing.status(Utc::now());
        let community = channel == Channel::Community;
        // A key missing in this build is shown once, as the feed's own state.
        let revoked = self
            .market
            .revoked
            .as_ref()
            .filter(|problem| problem.kind != ProblemKind::NoKey)
            .map(|problem| words::revocation_list(&problem.text));
        let empty = status.empty_text().map(|text| {
            let bad = matches!(status, Status::Failed(_));
            let warn = matches!(status, Status::NoKey(_));
            (
                text,
                if bad {
                    c.bad
                } else if warn {
                    c.warn
                } else {
                    c.faint
                },
            )
        });
        div()
            .flex()
            .flex_col()
            .p(px(s.pad))
            .gap(px(s.pad_small))
            .when(community, |el| {
                el.child(
                    div()
                        .p(px(s.pad_small))
                        .rounded(px(theme.radii.row))
                        .border_1()
                        .border_color(hsla(c.warn.fade(0.35)))
                        .bg(hsla(c.warn.fade(theme.opacity.pill_soft)))
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.warn))
                        .child(words::community_notice()),
                )
            })
            .when_some(self.market_error.clone(), |el, error| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.bad))
                        .child(error),
                )
            })
            .when_some(revoked, |el, text| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.bad))
                        .child(text),
                )
            })
            .when_some(status.warning(), |el, text| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.warn))
                        .child(text),
                )
            })
            .when(status == Status::Pending, |el| {
                el.child(note(
                    theme,
                    if self.market_refreshing {
                        words::reading_cached_index()
                    } else {
                        words::nothing_read_yet()
                    },
                ))
            })
            .when(listing.rows.is_empty(), |el| {
                el.child(note(theme, words::what_a_plugin_does()))
            })
            .when_some(empty, |el, (text, color)| {
                el.child(
                    div()
                        .text_size(px(s.text_small))
                        .text_color(hsla(color))
                        .child(text),
                )
            })
            .children(
                listing
                    .rows
                    .iter()
                    .map(|row| self.market_row(channel, row, cx)),
            )
    }

    /// One listed plugin. It has a source link and no install button: the source is a
    /// repository, not an archive.
    fn market_row(&self, channel: Channel, row: &MarketRow, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let verified = channel == Channel::Verified;
        let badge_color = if verified { c.good } else { c.warn };
        let link = row.source.clone();
        div()
            .flex_none()
            .flex()
            .flex_col()
            .p(px(s.pad))
            .gap(px(s.small))
            .rounded(px(theme.radii.row))
            .border(px(s.card_border_width))
            .border_color(hsla(c.line))
            .bg(hsla(c.card_base))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(s.pad_small))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(s.text_title))
                            .text_color(hsla(c.ink))
                            .child(row.name.clone()),
                    )
                    .child(pill(
                        theme,
                        row.label,
                        badge_color,
                        badge_color.fade(theme.opacity.pill_soft),
                    )),
            )
            .child(
                div()
                    .truncate()
                    .font(self.fonts.mono.clone())
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(format!("{} · {}", row.version, row.id)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .text_size(px(s.text_small))
                    .child(
                        div()
                            .id(SharedString::from(format!(
                                "source-{}-{}",
                                channel_name(channel),
                                row.id
                            )))
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .cursor_pointer()
                            .text_color(hsla(c.accent_2))
                            .hover(|style| style.underline())
                            .tooltip(tip(
                                row.source.clone().into(),
                                self.theme.clone(),
                                self.fonts.ui.clone(),
                            ))
                            .child(row.source_text.clone())
                            .on_click(cx.listener(move |_, _, _, cx| {
                                if link.starts_with("https://") {
                                    cx.open_url(&link);
                                }
                            })),
                    )
                    .child(
                        div()
                            .flex_none()
                            .font(self.fonts.mono.clone())
                            .text_color(hsla(c.faint))
                            .child(format!("sha256 {}", row.hash)),
                    ),
            )
    }

    fn community(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        self.market_tab(
            "community-plugin-list",
            Channel::Community,
            self.import_form(window, cx),
            cx,
        )
    }

    fn import_form(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let open = self.import_open;
        let duration = Duration::from_millis(theme.motion.plugin_import_ms);
        let animating = !cx.reduce_motion()
            && self
                .import_moved_at
                .is_some_and(|at| at.elapsed() < duration);
        if !open && !animating {
            return None;
        }
        let (before, after) = self.url.split();
        let empty = before.is_empty() && after.is_empty();
        let editable = open && matches!(self.import, Import::Idle);
        let focused = editable && self.url_focus.is_focused(window);
        let import_label = match self.import {
            Import::Downloading => words::downloading(),
            Import::Installing => words::installing(),
            _ => words::import_custom(),
        };
        let field = div()
            .id("custom-plugin-url")
            .flex_1()
            .min_w(px(220.))
            .h(px(s.button + s.small))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .rounded(px(theme.radii.button))
            .border(px(s.card_border_width))
            .border_color(hsla(if focused { c.accent_2 } else { c.line }))
            .when(focused, |el| el.shadow(vec![focus_ring(theme)]))
            .bg(hsla(c.base))
            .font(self.fonts.mono.clone())
            .text_size(px(s.text_small))
            .when(editable, |el| {
                el.cursor_text()
                    .track_focus(&self.url_focus)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            this.url_focus.focus(window, cx);
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
                    .on_key_down(cx.listener(Self::url_key))
            })
            .child(before)
            .when(focused, |el| {
                el.child(
                    div()
                        .flex_none()
                        .w(px(s.card_border_width))
                        .h(px(s.text_small))
                        .bg(hsla(c.accent_2)),
                )
            })
            .child(after)
            .when(empty, |el| {
                el.child(div().text_color(hsla(c.faint)).child(words::paste_url()))
            });
        let form = div()
            .flex_none()
            .px(px(s.pad))
            .py(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line))
            .bg(hsla(c.raised))
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(s.pad_small))
                    .child(field)
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .items_center()
                            .gap(px(s.small))
                            .child(
                                button(theme, "close-custom-import", words::close(), false)
                                    .text_size(px(s.text_small))
                                    .when(!editable, |el| disabled(el, theme, false))
                                    .when(editable, |el| {
                                        el.on_click(cx.listener(|this, _, window, cx| {
                                            this.toggle_import(window, cx)
                                        }))
                                    }),
                            )
                            .child(
                                button(theme, "import-custom-plugin", import_label, true)
                                    .text_size(px(s.text_small))
                                    .when(editable, |el| {
                                        el.on_click(cx.listener(|this, _, window, cx| {
                                            this.download_plugin(window, cx)
                                        }))
                                    })
                                    .when(!editable, |el| disabled(el, theme, true)),
                            ),
                    ),
            )
            .when_some(self.import_error.clone(), |el, error| {
                el.child(
                    div()
                        .id("custom-import-error")
                        .max_h(px(120.))
                        .overflow_y_scroll()
                        .text_size(px(s.text_small))
                        .text_color(hsla(c.bad))
                        .child(error),
                )
            });
        Some(if animating {
            let offset = s.pad_small;
            form.with_animation(
                ElementId::NamedInteger("custom-import".into(), self.import_moves),
                Animation::new(duration).with_easing(ease_in_out),
                move |el, t| {
                    let shown = if open { t } else { 1. - t };
                    el.relative().top(px(-offset * (1. - shown))).opacity(shown)
                },
            )
            .into_any_element()
        } else {
            form.into_any_element()
        })
    }

    fn my_plugins_bar(&self, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let busy = self.busy;
        let status = if busy {
            words::reading_plugins()
        } else if self.rows.readable.is_empty() && self.rows.broken.is_empty() {
            words::no_installed()
        } else {
            words::what_a_plugin_does()
        };
        div()
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .py(px(s.pad_small))
            .border_b_1()
            .border_color(hsla(c.line_soft))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(s.text_small))
                    .text_color(hsla(c.muted))
                    .child(status),
            )
            .child(
                button(
                    theme,
                    "refresh-mine",
                    if busy {
                        words::refreshing()
                    } else {
                        words::refresh()
                    },
                    false,
                )
                .text_size(px(s.text_small))
                .when(busy, |el| disabled(el, theme, false))
                .when(!busy, |el| {
                    el.on_click(cx.listener(|this, _, _, cx| this.refresh(cx)))
                }),
            )
    }

    fn my_plugins(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(self.my_plugins_bar(cx))
            .child(
                div()
                    .id("installed-plugins")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .p(px(s.pad))
                            .gap(px(s.pad_small))
                            .when_some(plugins::revoked_notice(&self.quarantined), |el, notice| {
                                el.child(
                                    div()
                                        .text_size(px(s.text_small))
                                        .text_color(hsla(c.warn))
                                        .child(notice),
                                )
                            })
                            .when_some(self.quarantine_error.clone(), |el, error| {
                                el.child(
                                    div()
                                        .text_size(px(s.text_small))
                                        .text_color(hsla(c.bad))
                                        .child(words::revoked_grants_error(&error)),
                                )
                            })
                            .when_some(self.renew_error.clone(), |el, error| {
                                el.child(
                                    div()
                                        .text_size(px(s.text_small))
                                        .text_color(hsla(c.bad))
                                        .child(words::renew_leases_error(&error)),
                                )
                            })
                            .when_some(self.error.clone(), |el, error| {
                                el.child(
                                    div()
                                        .text_size(px(s.text_small))
                                        .text_color(hsla(c.bad))
                                        .child(error),
                                )
                            })
                            .children(self.rows.broken.iter().map(|plugin| {
                                div()
                                    .text_size(px(s.text_small))
                                    .text_color(hsla(c.bad))
                                    .child(words::broken_plugin(&plugin.id, &plugin.reason))
                            }))
                            .when(
                                self.rows.readable.is_empty()
                                    && self.rows.broken.is_empty()
                                    && self.error.is_none(),
                                |el| {
                                    el.child(note(
                                        theme,
                                        if self.busy {
                                            words::reading_plugins()
                                        } else {
                                            words::no_installed()
                                        },
                                    ))
                                },
                            )
                            .children(self.rows.readable.iter().map(|row| {
                                let manifest = &row.manifest;
                                let plugin = manifest.clone();
                                let run_id = manifest.id.clone();
                                let running = self.running.contains_key(&run_id);
                                div()
                                    .id(SharedString::from(manifest.id.clone()))
                                    .flex_none()
                                    .flex()
                                    .flex_col()
                                    .p(px(s.pad))
                                    .gap(px(s.small))
                                    .rounded(px(theme.radii.row))
                                    .border(px(s.card_border_width))
                                    .border_color(hsla(c.line))
                                    .bg(hsla(c.card_base))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(s.pad_small))
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(2.))
                                                    .child(
                                                        div()
                                                            .truncate()
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .text_size(px(s.text_title))
                                                            .text_color(hsla(c.ink))
                                                            .child(manifest.name.clone()),
                                                    )
                                                    .child(
                                                        div()
                                                            .truncate()
                                                            .font(self.fonts.mono.clone())
                                                            .text_size(px(s.text_small))
                                                            .text_color(hsla(c.muted))
                                                            .child(format!(
                                                                "{} · {}",
                                                                manifest.version, manifest.id
                                                            )),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .flex_none()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(s.small))
                                                    .child(
                                                        button(
                                                            theme,
                                                            SharedString::from(format!(
                                                                "run-plugin-{}",
                                                                manifest.id
                                                            )),
                                                            if running {
                                                                words::running()
                                                            } else {
                                                                words::run()
                                                            },
                                                            false,
                                                        )
                                                        .text_size(px(s.text_small))
                                                        .when(!running, |el| {
                                                            el.text_color(hsla(c.ink)).on_click(
                                                                cx.listener(
                                                                    move |this, _, window, cx| {
                                                                        this.run_plugin(
                                                                            &run_id, window, cx,
                                                                        );
                                                                    },
                                                                ),
                                                            )
                                                        })
                                                        .when(running, |el| {
                                                            disabled(el, theme, false)
                                                        }),
                                                    )
                                                    .child(
                                                        button(
                                                            theme,
                                                            SharedString::from(format!(
                                                                "plugin-activity-{}",
                                                                manifest.id
                                                            )),
                                                            words::activity(),
                                                            false,
                                                        )
                                                        .text_size(px(s.text_small))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                let theme = this.theme.clone();
                                                                this.activity =
                                                                    Some(cx.new(|cx| {
                                                                        ActivityPanel::new(
                                                                            &plugin, theme, cx,
                                                                        )
                                                                    }));
                                                                this.focus_pending = true;
                                                                cx.notify();
                                                            },
                                                        )),
                                                    ),
                                            ),
                                    )
                                    .when(row.lease_expired, |el| {
                                        el.child(
                                            div()
                                                .text_size(px(s.text_small))
                                                .text_color(hsla(c.warn))
                                                .child(words::lease_expired()),
                                        )
                                    })
                                    .when(!row.permissions.is_empty(), |el| {
                                        el.child(div().flex().flex_col().pt(px(s.small)).children(
                                            row.permissions.iter().map(|permission| {
                                                self.permission(manifest, permission, cx)
                                            }),
                                        ))
                                    })
                            })),
                    ),
            )
    }

    fn activity_view(&self, activity: &Entity<ActivityPanel>, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_none()
                    .flex()
                    .items_center()
                    .gap(px(s.pad_small))
                    .px(px(s.pad))
                    .py(px(s.pad_small))
                    .border_b_1()
                    .border_color(hsla(c.line_soft))
                    .child(
                        button(theme, "plugin-activity-back", words::back(), false)
                            .text_size(px(s.text_small))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.activity = None;
                                this.root_focus.focus(window, cx);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(activity.clone()),
            )
    }

    fn permission(
        &self,
        manifest: &Arc<Manifest>,
        permission: &PermissionRow,
        cx: &mut Context<Self>,
    ) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        let disabled_switch = self.busy || permission.unavailable.is_some();
        let granted = permission.granted;
        let name = permission.name.clone();
        let net_scope = manifest
            .permissions
            .net
            .as_ref()
            .filter(|_| name == "net")
            .map(|net| {
                words::net_scope(
                    &net.hosts.join(", "),
                    net.requests_per_minute,
                    net.megabytes_per_day,
                )
            });
        let manifest_id = manifest.id.clone();
        let manifest = manifest.clone();
        let switch = toggle_enabled(
            theme,
            SharedString::from(format!("perm-{manifest_id}-{name}")),
            granted,
            !disabled_switch,
        )
        .when(!disabled_switch, |el| {
            el.on_click(cx.listener(move |this, _, _, cx| {
                let manifest = manifest.clone();
                let name = name.clone();
                this.update_rows(
                    move |paths| {
                        plugins::require_person()?;
                        plugins::set_permission(paths, &manifest, &name, !granted, Utc::now())
                    },
                    cx,
                );
            }))
        });
        div()
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad))
            .px(px(s.pad_small))
            .py(px(s.pad_small))
            .border_t_1()
            .border_color(hsla(c.line_soft))
            .when(permission.dangerous, |el| {
                el.rounded(px(theme.radii.row))
                    .bg(hsla(c.warn.fade(theme.opacity.pill_soft)))
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_size(px(s.text_label))
                    .text_color(hsla(if permission.dangerous { c.warn } else { c.text }))
                    .child(permission.name.clone())
                    .when_some(permission.unavailable, |el, reason| {
                        el.child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.muted))
                                .child(reason),
                        )
                    })
                    .when_some(net_scope, |el, scope| {
                        el.child(
                            div()
                                .text_size(px(s.text_small))
                                .text_color(hsla(c.muted))
                                .child(scope),
                        )
                    }),
            )
            .child(switch)
    }
}

impl Render for PluginsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_focus(window, cx);
        let theme = &self.theme;
        let transparent = theme.transparency.enabled;
        apply_appearance(window, &mut self.applied_appearance, transparent);
        let content = match self.tab {
            Tab::Marketplace => self
                .market_tab("marketplace-plugin-list", Channel::Verified, None, cx)
                .into_any_element(),
            Tab::Community => self.community(window, cx).into_any_element(),
            Tab::Mine => match &self.activity {
                Some(activity) => self.activity_view(activity, cx).into_any_element(),
                None => self.my_plugins(cx).into_any_element(),
            },
        };
        div()
            .id("plugins-window")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .overflow_hidden()
            .bg(hsla(theme.backdrop(theme.colors.base)))
            .font(self.fonts.ui.clone())
            .text_size(px(theme.sizes.text))
            .text_color(hsla(theme.colors.text))
            .track_focus(&self.root_focus)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    if matches!(this.import, Import::Idle) && !this.import_open {
                        this.root_focus.focus(window, cx);
                    }
                }),
            )
            .child(self.header(cx))
            .child(self.tabs(cx))
            .child(content)
            .children(match &self.import {
                Import::Review(review) => Some(
                    super::widgets::dialog_layer(
                        theme,
                        "plugin-enter",
                        plugin_install::dialog(review, &self.install_focus, self.busy, theme, cx)
                            .bg(hsla(theme.colors.scrim)),
                    )
                    .into_any_element(),
                ),
                Import::Adopt(review) => Some(
                    plugin_adopt::dialog(review, &self.install_focus, self.busy, theme, cx)
                        .into_any_element(),
                ),
                _ => None,
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn permission_switch_builds_with_one_hover_style() {
        // A second hover style trips a GPUI debug assertion while the element is built.
        let theme = Theme::default();
        for on in [false, true] {
            for enabled in [false, true] {
                let _ = toggle_enabled(&theme, "perm", on, enabled);
            }
        }
    }

    #[test]
    fn escape_dismisses_only_the_topmost_plugins_layer() {
        assert_eq!(
            resolve_plugins_escape(PluginsLayerState {
                busy_import: true,
                adopt_open: true,
                review_open: true,
                import_open: true,
                activity_open: true,
            }),
            PluginsEscapeAction::Ignore
        );
        assert_eq!(
            resolve_plugins_escape(PluginsLayerState {
                adopt_open: true,
                review_open: true,
                import_open: true,
                activity_open: true,
                ..Default::default()
            }),
            PluginsEscapeAction::CancelAdopt
        );
        assert_eq!(
            resolve_plugins_escape(PluginsLayerState {
                review_open: true,
                import_open: true,
                activity_open: true,
                ..Default::default()
            }),
            PluginsEscapeAction::CancelReview
        );
        assert_eq!(
            resolve_plugins_escape(PluginsLayerState {
                import_open: true,
                activity_open: true,
                ..Default::default()
            }),
            PluginsEscapeAction::CloseImport
        );
        assert_eq!(
            resolve_plugins_escape(PluginsLayerState {
                activity_open: true,
                ..Default::default()
            }),
            PluginsEscapeAction::CloseActivity
        );
        assert_eq!(
            resolve_plugins_escape(PluginsLayerState::default()),
            PluginsEscapeAction::CloseWindow
        );
    }

    #[test]
    fn focus_target_tracks_topmost_plugins_layer() {
        assert_eq!(
            resolve_plugins_focus(PluginsLayerState {
                adopt_open: true,
                import_open: true,
                ..Default::default()
            }),
            PluginsFocusTarget::InstallModal
        );
        assert_eq!(
            resolve_plugins_focus(PluginsLayerState {
                review_open: true,
                import_open: true,
                ..Default::default()
            }),
            PluginsFocusTarget::InstallModal
        );
        assert_eq!(
            resolve_plugins_focus(PluginsLayerState {
                import_open: true,
                ..Default::default()
            }),
            PluginsFocusTarget::ImportUrl
        );
        assert_eq!(
            resolve_plugins_focus(PluginsLayerState {
                busy_import: true,
                import_open: true,
                ..Default::default()
            }),
            PluginsFocusTarget::Root
        );
        assert_eq!(
            resolve_plugins_focus(PluginsLayerState::default()),
            PluginsFocusTarget::Root
        );
    }
}
