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
    FontWeight, KeyDownEvent, SharedString, TitlebarOptions, WeakEntity, Window,
    WindowBackgroundAppearance, WindowBounds, WindowHandle, WindowKind, WindowOptions, div,
    ease_in_out, prelude::*, px, size,
};
use roomia_plugin::{install::Paths, manifest::Manifest, market::Channel};

use super::{
    RoomiaApp, plugin_adopt,
    plugin_approval::ApprovalDialog,
    plugin_install,
    plugin_log::ActivityPanel,
    widgets::{Fonts, Icon, button, hsla, icon, note, tip, toggle},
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

impl RoomiaApp {
    pub(super) fn open_plugins(&mut self, cx: &mut Context<Self>) {
        self.dropdown.close();
        if let Some(handle) = self.plugins_window
            && handle
                .update(cx, |plugins, window, cx| {
                    window.activate_window();
                    if plugins.tab == Tab::Mine {
                        plugins.refresh(cx);
                    }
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
        self.plugins_window = match opened {
            Ok(handle) => Some(handle),
            Err(error) => {
                eprintln!("could not open the Plugins window: {error:#}");
                None
            }
        };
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
            if !request.remaining().is_zero()
                && let Ok(dialog) =
                    ApprovalDialog::open(request, self.theme.clone(), self.fonts.clone(), cx)
            {
                self.approval_dialog = Some(dialog);
                break;
            }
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
        } else if self.url_focus.is_focused(window) {
            window.blur(cx);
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
            if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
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
        window.blur(cx);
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
        window.blur(cx);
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

    fn tabs(&self, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .h(px(s.bar_height))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(s.tiny))
            .px(px(s.pad_small))
            .bg(hsla(theme.backdrop(c.bar)))
            .border_b(px(s.card_border_width))
            .border_color(hsla(c.line))
            .children(Tab::ALL.map(|tab| {
                let active = tab == self.tab;
                div()
                    .id(tab.id())
                    .h(px(s.row_height))
                    .px(px(s.pad_small + s.tiny))
                    .rounded(px(theme.radii.row))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_size(px(s.text_label))
                    .text_color(hsla(if active { c.text } else { c.faint }))
                    .when(active, |el| el.bg(hsla(c.raised)))
                    .when(!active, |el| el.hover(|style| style.bg(hsla(c.hover))))
                    .child(tab.label())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if (this.tab == tab && this.activity.is_none())
                            || matches!(this.import, Import::Installing)
                        {
                            return;
                        }
                        if this.url_focus.is_focused(window) {
                            window.blur(cx);
                        }
                        this.import_moved_at = None;
                        this.tab = tab;
                        this.activity = None;
                        if tab == Tab::Mine {
                            this.refresh(cx);
                        }
                        cx.notify();
                    }))
            }))
            .child(div().flex_1())
            .child(
                div()
                    .id("close-plugins")
                    .flex()
                    .flex_none()
                    .size(px(s.button))
                    .rounded(px(theme.radii.button))
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|style| style.bg(hsla(c.hover)))
                    .tooltip(tip(
                        words::close().into(),
                        self.theme.clone(),
                        self.fonts.ui.clone(),
                    ))
                    .child(icon(Icon::Close, s.icon, c.faint))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.close_approval(cx);
                        window.remove_window();
                    })),
            )
    }

    /// One feed: the refresh bar on top and the scrolling list below it.
    fn market_tab(&self, id: &'static str, channel: Channel, cx: &mut Context<Self>) -> Div {
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(self.market_bar(channel, cx))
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
        div()
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad_small))
            .px(px(s.pad))
            .pt(px(s.pad_small))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(s.text_label))
                    .text_color(hsla(c.faint))
                    .child(self.market.listing(channel).refresh_line(refreshing)),
            )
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
                .when(refreshing, |el| {
                    el.cursor_default().opacity(theme.opacity.stopped)
                })
                .when(!refreshing, |el| {
                    el.on_click(cx.listener(|this, _, _, cx| this.refresh_market(cx)))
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
            .gap(px(s.gap))
            // Keep the last row clear of the import button.
            .when(community, |el| el.pb(px(s.pad * 2. + s.bar_height)))
            .when(community, |el| {
                el.child(
                    div()
                        .text_size(px(s.text_label))
                        .text_color(hsla(c.warn))
                        .child(words::community_notice()),
                )
            })
            .when_some(self.market_error.clone(), |el, error| {
                el.child(div().text_color(hsla(c.bad)).child(error))
            })
            .when_some(revoked, |el, text| {
                el.child(div().text_color(hsla(c.bad)).child(text))
            })
            .when_some(status.warning(), |el, text| {
                el.child(div().text_color(hsla(c.warn)).child(text))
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
                el.child(div().text_color(hsla(color)).child(text))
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
        let link = row.source.clone();
        div()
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
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_size(px(s.text_title))
                            .child(row.name.clone()),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_size(px(s.text_small))
                            .text_color(hsla(if verified { c.good } else { c.warn }))
                            .child(row.label),
                    ),
            )
            .child(
                div()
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
                            .text_color(hsla(c.muted))
                            .child(format!("sha256 {}", row.hash)),
                    ),
            )
    }

    fn community(&self, window: &Window, cx: &mut Context<Self>) -> Div {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .child(self.market_tab("community-plugin-list", Channel::Community, cx))
            .children(self.import_form(window, cx))
            .child(
                div()
                    .id("toggle-custom-import")
                    .absolute()
                    .bottom(px(s.pad))
                    .right(px(s.pad))
                    .size(px(s.bar_height))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(hsla(c.accent))
                    .text_size(px(s.text_title))
                    .text_color(hsla(c.text))
                    .cursor_pointer()
                    .hover(|style| style.bg(hsla(c.accent_2)))
                    .tooltip(tip(
                        words::import_custom().into(),
                        self.theme.clone(),
                        self.fonts.ui.clone(),
                    ))
                    .child("+")
                    .on_click(cx.listener(|this, _, window, cx| this.toggle_import(window, cx))),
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
            .h(px(s.button + s.small))
            .px(px(s.pad_small))
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .rounded(px(theme.radii.button))
            .border(px(s.card_border_width))
            .border_color(hsla(if focused { c.accent } else { c.line }))
            .bg(hsla(c.base))
            .font(self.fonts.mono.clone())
            .text_size(px(s.text_small))
            .when(editable, |el| {
                el.cursor_text()
                    .track_focus(&self.url_focus)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.url_focus.focus(window, cx);
                        cx.notify();
                    }))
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
        let bottom = s.pad + s.bar_height + s.pad_small;
        let form = div()
            .absolute()
            .bottom(px(bottom))
            .right(px(s.pad))
            .w(px(s.dialog_width))
            .max_w_full()
            .p(px(s.pad))
            .rounded(px(theme.radii.row))
            .border(px(s.card_border_width))
            .border_color(hsla(c.line))
            .bg(hsla(c.raised))
            .flex()
            .flex_col()
            .gap(px(s.pad_small))
            .when(open, |el| el.occlude())
            .child(field)
            .child(
                div().flex().child(
                    button(theme, "import-custom-plugin", import_label, true)
                        .when(editable, |el| {
                            el.on_click(
                                cx.listener(|this, _, window, cx| this.download_plugin(window, cx)),
                            )
                        })
                        .when(!editable, |el| {
                            el.cursor_default().opacity(theme.opacity.stopped)
                        }),
                ),
            )
            .when_some(self.import_error.clone(), |el, error| {
                el.child(div().text_color(hsla(c.bad)).child(error))
            });
        Some(if animating {
            let offset = s.pad_small;
            form.with_animation(
                ElementId::NamedInteger("custom-import".into(), self.import_moves),
                Animation::new(duration).with_easing(ease_in_out),
                move |el, t| {
                    let shown = if open { t } else { 1. - t };
                    el.opacity(shown).bottom(px(bottom - offset * (1. - shown)))
                },
            )
            .into_any_element()
        } else {
            form.into_any_element()
        })
    }

    fn my_plugins(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let s = &theme.sizes;
        let c = &theme.colors;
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
                    .gap(px(s.gap))
                    .when_some(plugins::revoked_notice(&self.quarantined), |el, notice| {
                        el.child(div().text_color(hsla(c.warn)).child(notice))
                    })
                    .when_some(self.quarantine_error.clone(), |el, error| {
                        el.child(
                            div()
                                .text_color(hsla(c.bad))
                                .child(words::revoked_grants_error(&error)),
                        )
                    })
                    .when_some(self.renew_error.clone(), |el, error| {
                        el.child(
                            div()
                                .text_color(hsla(c.bad))
                                .child(words::renew_leases_error(&error)),
                        )
                    })
                    .when_some(self.error.clone(), |el, error| {
                        el.child(div().text_color(hsla(c.bad)).child(error))
                    })
                    .children(self.rows.broken.iter().map(|plugin| {
                        div()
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
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_size(px(s.text_title))
                                            .child(manifest.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .gap(px(s.small))
                                            .child(
                                                button(
                                                    theme,
                                                    "run-plugin",
                                                    if running {
                                                        words::running()
                                                    } else {
                                                        words::run()
                                                    },
                                                    false,
                                                )
                                                .when(running, |el| {
                                                    el.cursor_default()
                                                        .opacity(theme.opacity.stopped)
                                                })
                                                .when(!running, |el| {
                                                    el.on_click(cx.listener(
                                                        move |this, _, window, cx| {
                                                            this.run_plugin(&run_id, window, cx);
                                                        },
                                                    ))
                                                }),
                                            )
                                            .child(
                                                button(
                                                    theme,
                                                    "plugin-activity",
                                                    words::activity(),
                                                    false,
                                                )
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    let theme = this.theme.clone();
                                                    this.activity = Some(cx.new(|cx| {
                                                        ActivityPanel::new(&plugin, theme, cx)
                                                    }));
                                                    cx.notify();
                                                })),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .text_color(hsla(c.muted))
                                    .child(format!("{} · {}", manifest.version, manifest.id)),
                            )
                            .when(row.lease_expired, |el| {
                                el.child(
                                    div().text_color(hsla(c.warn)).child(words::lease_expired()),
                                )
                            })
                            .children(
                                row.permissions
                                    .iter()
                                    .map(|permission| self.permission(manifest, permission, cx)),
                            )
                    })),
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
        let disabled = self.busy || permission.unavailable.is_some();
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
        let manifest = manifest.clone();
        let switch = toggle(theme, SharedString::from(name.clone()), granted)
            .when(disabled, |el| {
                el.cursor_default()
                    .opacity(theme.opacity.stopped)
                    .hover(|style| style.border_color(hsla(c.line)))
            })
            .when(!disabled, |el| {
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
            .flex()
            .items_center()
            .justify_between()
            .gap(px(s.pad))
            .px(px(s.pad_small))
            .py(px(s.small))
            .rounded(px(theme.radii.row))
            .when(permission.dangerous, |el| {
                el.bg(hsla(c.warn.fade(theme.opacity.pill_soft)))
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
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
        let theme = &self.theme;
        let appearance = if theme.transparency.enabled {
            WindowBackgroundAppearance::Transparent
        } else {
            WindowBackgroundAppearance::Opaque
        };
        if self.applied_appearance != Some(appearance) {
            window.set_background_appearance(appearance);
            self.applied_appearance = Some(appearance);
        }
        let content = match self.tab {
            Tab::Marketplace => div()
                .flex_1()
                .min_h_0()
                .child(self.market_tab("marketplace-plugin-list", Channel::Verified, cx))
                .into_any_element(),
            Tab::Community => self.community(window, cx).into_any_element(),
            Tab::Mine => match &self.activity {
                Some(activity) => activity.clone().into_any_element(),
                None => self.my_plugins(cx).into_any_element(),
            },
        };
        div()
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(hsla(theme.backdrop(theme.colors.base)))
            .font(self.fonts.ui.clone())
            .text_size(px(theme.sizes.text))
            .text_color(hsla(theme.colors.text))
            .child(self.tabs(cx))
            .child(content)
            .children(match &self.import {
                Import::Review(review) => Some(plugin_install::dialog(
                    review,
                    &self.install_focus,
                    self.busy,
                    theme,
                    cx,
                )),
                Import::Adopt(review) => Some(plugin_adopt::dialog(
                    review,
                    &self.install_focus,
                    self.busy,
                    theme,
                    cx,
                )),
                _ => None,
            })
    }
}
