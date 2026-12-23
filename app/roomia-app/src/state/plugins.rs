//! Plugin import, installed rows and permission changes.

use std::{
    env,
    ffi::OsStr,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context, Result, ensure};
use chrono::{DateTime, Utc};
use roomia_core::room::Room;
use roomia_platform::fs as platform_fs;
use roomia_plugin::{
    broker,
    grants::{self, By, Grants},
    install::{
        self, Adoption, AdoptionInfo, BrokenPlugin, InstallOutcome, OriginDisplay, Package, Paths,
    },
    manifest::Manifest,
    market::{
        Channel, Entry, Index,
        client::{self, Config, Fetch},
    },
};

use super::plugin_approval::{AppApprover, ApprovalSender};

mod words {
    use roomia_i18n::t;

    pub fn enter_https_url() -> &'static str {
        t(
            "plugins_state.enter_https_url",
            "Enter an HTTPS plugin archive URL",
        )
    }
    pub fn require_person() -> &'static str {
        t(
            "plugins_state.require_person",
            "Changing plugin grants requires a person outside a Roomia call",
        )
    }
    pub fn no_cached_copy() -> &'static str {
        t(
            "plugins_state.no_cached_copy",
            "No cached copy yet. Press Refresh to fetch the feed.",
        )
    }
    pub fn no_plugins_listed() -> &'static str {
        t(
            "plugins_state.no_plugins_listed",
            "No plugins are listed in this feed yet.",
        )
    }
    pub fn offline_showing(date: &str, problem: &str) -> String {
        // The problem text can hold braces, so it goes in last.
        let text = t(
            "plugins_state.offline_showing",
            "Offline. Showing the cached copy published {date}. {problem}",
        );
        text.replace("{date}", date).replace("{problem}", problem)
    }
    pub fn refresh_failed(problem: &str, date: &str) -> String {
        let text = t(
            "plugins_state.refresh_failed",
            "Refresh failed: {problem}. Showing the cached copy published {date}.",
        );
        text.replace("{date}", date).replace("{problem}", problem)
    }
    pub fn old_copy(date: &str, days: &str) -> String {
        let text = t(
            "plugins_state.old_copy",
            "This copy was published {date}, over {days} days ago. Press Refresh.",
        );
        text.replace("{date}", date).replace("{days}", days)
    }
    pub fn refreshing() -> &'static str {
        t("plugins_state.refreshing", "Refreshing…")
    }
    pub fn last_refreshed(time: &str) -> String {
        t("plugins_state.last_refreshed", "Last refreshed {time}").replace("{time}", time)
    }
    pub fn cached_copy_published(date: &str) -> String {
        let text = t(
            "plugins_state.cached_copy_published",
            "Cached copy published {date}",
        );
        text.replace("{date}", date)
    }
    pub fn not_refreshed() -> &'static str {
        t("plugins_state.not_refreshed", "Not refreshed")
    }
    pub fn revoked_notice(ids: &str) -> String {
        let text = t(
            "plugins_state.revoked_notice",
            "Revoked in the marketplace: {ids}. All their grants were removed.",
        );
        text.replace("{ids}", ids)
    }
    pub fn not_declared(id: &str, permission: &str) -> String {
        let text = t(
            "plugins_state.not_declared",
            "{id} does not declare an available {permission} permission",
        );
        text.replace("{id}", id).replace("{permission}", permission)
    }
    pub fn changed_on_disk(id: &str) -> String {
        let text = t(
            "plugins_state.changed_on_disk",
            "{id} changed on disk. Review its permissions again.",
        );
        text.replace("{id}", id)
    }
    pub fn no_activity_log() -> &'static str {
        t(
            "plugins_state.no_activity_log",
            "Could not locate the plugin activity log",
        )
    }
    pub fn no_host() -> &'static str {
        t("plugins_state.no_host", "Could not find roomia-plugin-host")
    }
    pub fn resolve_host() -> &'static str {
        t("plugins_state.resolve_host", "Resolving roomia-plugin-host")
    }
    pub fn read_installed() -> &'static str {
        t("plugins_state.read_installed", "Reading installed plugins")
    }
    pub fn read_grants() -> &'static str {
        t("plugins_state.read_grants", "Reading plugin grants")
    }
    pub fn read_installed_plugin() -> &'static str {
        t(
            "plugins_state.read_installed_plugin",
            "Reading the installed plugin",
        )
    }
    pub fn verify_module() -> &'static str {
        t("plugins_state.verify_module", "Verifying the plugin module")
    }
    pub fn update_grants() -> &'static str {
        t("plugins_state.update_grants", "Updating plugin grants")
    }
    pub fn unavailable_pending_review() -> &'static str {
        t(
            "plugins_state.unavailable_pending_review",
            "Unavailable pending review",
        )
    }
    pub fn available_step_1() -> &'static str {
        t("plugins_state.available_step_1", "Available from step 1")
    }
    pub fn available_step_2() -> &'static str {
        t("plugins_state.available_step_2", "Available from step 2")
    }
    pub fn available_step_3() -> &'static str {
        t("plugins_state.available_step_3", "Available from step 3")
    }
    pub fn unavailable_in_version() -> &'static str {
        t(
            "plugins_state.unavailable_in_version",
            "Unavailable in this version",
        )
    }
    pub fn scope_net(hosts: &str, rpm: u64, mb: u64) -> String {
        t(
            "plugin_install.scope_net",
            "HTTPS to {hosts} · {rpm} requests/min · {mb} MiB/day",
        )
        .replace("{hosts}", hosts)
        .replace("{rpm}", &rpm.to_string())
        .replace("{mb}", &mb.to_string())
    }
    pub fn scope_jobs(agents: &str, max_per_day: u64) -> String {
        t(
            "plugin_install.scope_jobs",
            "{agents} · {max_per_day} jobs/day",
        )
        .replace("{agents}", agents)
        .replace("{max_per_day}", &max_per_day.to_string())
    }
    pub fn adoption_heading_local(id: &str) -> String {
        t(
            "plugin_adopt.heading_local",
            "Existing local state for {id} does not belong to an installed pin.",
        )
        .replace("{id}", id)
    }
    pub fn adoption_heading_legacy(id: &str) -> String {
        t(
            "plugin_adopt.heading_legacy",
            "Legacy install of {id} will adopt its first origin (one-way).",
        )
        .replace("{id}", id)
    }
    pub fn adoption_heading_other(id: &str) -> String {
        t(
            "plugin_adopt.heading_other",
            "{id} is already installed from a different origin.",
        )
        .replace("{id}", id)
    }
    pub fn origin_with_digest(kind: &str, digest: &str) -> String {
        t("plugin_adopt.origin_digest", "kind={kind} digest={digest}")
            .replace("{kind}", kind)
            .replace("{digest}", digest)
    }
    pub fn origin_without_digest(kind: &str) -> String {
        t("plugin_adopt.origin_no_digest", "kind={kind} (no digest)").replace("{kind}", kind)
    }
    pub fn none() -> &'static str {
        t("plugin_adopt.none", "(none)")
    }
    pub fn old_source(origin: &str) -> String {
        t("plugin_adopt.old_source", "Old source: {origin}").replace("{origin}", origin)
    }
    pub fn old_version(version: &str) -> String {
        t("plugin_adopt.old_version", "Old version: {version}").replace("{version}", version)
    }
    pub fn old_commit(commit: &str) -> String {
        t("plugin_adopt.old_commit", "Old commit: {commit}").replace("{commit}", commit)
    }
    pub fn old_module_sha256(hash: &str) -> String {
        t(
            "plugin_adopt.old_module_sha256",
            "Old module SHA-256: {hash}",
        )
        .replace("{hash}", hash)
    }
    pub fn new_source(origin: &str) -> String {
        t("plugin_adopt.new_source", "New source: {origin}").replace("{origin}", origin)
    }
    pub fn new_version(version: &str) -> String {
        t("plugin_adopt.new_version", "New version: {version}").replace("{version}", version)
    }
    pub fn new_commit(commit: &str) -> String {
        t("plugin_adopt.new_commit", "New commit: {commit}").replace("{commit}", commit)
    }
    pub fn new_module_sha256(hash: &str) -> String {
        t(
            "plugin_adopt.new_module_sha256",
            "New module SHA-256: {hash}",
        )
        .replace("{hash}", hash)
    }
    pub fn moves() -> String {
        t("plugin_adopt.moves", "What moves:").to_owned()
    }
    pub fn moves_in_place() -> String {
        t("plugin_adopt.moves_in_place", "What is adopted in place:").to_owned()
    }
    pub fn storage_moved(count: usize, old: &str, new: &str) -> String {
        t(
            "plugin_adopt.storage_moved",
            "Storage records: {count} record(s) (plugin-data/{old} -> plugin-data/{new})",
        )
        .replace("{count}", &count.to_string())
        .replace("{old}", old)
        .replace("{new}", new)
    }
    pub fn storage_in_place(count: usize, key: &str) -> String {
        t(
            "plugin_adopt.storage_in_place",
            "Storage records: {count} record(s) (kept in plugin-data/{key})",
        )
        .replace("{count}", &count.to_string())
        .replace("{key}", key)
    }
    pub fn storage_none() -> String {
        t("plugin_adopt.storage_none", "Storage records: none").to_owned()
    }
    pub fn settings_moved(old: &str, new: &str) -> String {
        t(
            "plugin_adopt.settings_moved",
            "Settings file: plugins/{old}.toml -> plugins/{new}.toml",
        )
        .replace("{old}", old)
        .replace("{new}", new)
    }
    pub fn settings_in_place(key: &str) -> String {
        t(
            "plugin_adopt.settings_in_place",
            "Settings file: kept at plugins/{key}.toml",
        )
        .replace("{key}", key)
    }
    pub fn settings_none() -> String {
        t("plugin_adopt.settings_none", "Settings file: none").to_owned()
    }
    pub fn grants_moved(count: usize) -> String {
        t(
            "plugin_adopt.grants_moved",
            "Grants: {count} grant(s) re-keyed in grants.toml (dangerous permissions require re-confirmation)",
        )
        .replace("{count}", &count.to_string())
    }
    pub fn grants_in_place(count: usize) -> String {
        t(
            "plugin_adopt.grants_in_place",
            "Grants: {count} existing grant(s) (dangerous permissions require re-confirmation)",
        )
        .replace("{count}", &count.to_string())
    }
    pub fn grants_none() -> String {
        t("plugin_adopt.grants_none", "Grants: none").to_owned()
    }
    pub fn secrets_moved(count: usize, old: &str, new: &str) -> String {
        t(
            "plugin_adopt.secrets_moved",
            "Keyring secrets: {count} entry(ies) of {old} moved to {new}, each old entry deleted only after its copy is stored",
        )
        .replace("{count}", &count.to_string())
        .replace("{old}", old)
        .replace("{new}", new)
    }
    pub fn secrets_in_place(count: usize, key: &str) -> String {
        t(
            "plugin_adopt.secrets_in_place",
            "Keyring secrets: {count} entry(ies) (kept under {key}); this plugin can read the ones it declares",
        )
        .replace("{count}", &count.to_string())
        .replace("{key}", key)
    }
    pub fn secrets_none() -> String {
        t("plugin_adopt.secrets_none", "Keyring secrets: none").to_owned()
    }
}

/// What My plugins shows: a row per readable plugin and the ones that cannot be read.
#[derive(Default)]
pub struct PluginRows {
    pub readable: Vec<PluginRow>,
    pub broken: Vec<BrokenPlugin>,
}

pub struct PluginRow {
    pub manifest: Arc<Manifest>,
    pub permissions: Vec<PermissionRow>,
    pub lease_expired: bool,
}

pub struct PermissionRow {
    pub name: String,
    pub dangerous: bool,
    pub granted: bool,
    pub unavailable: Option<&'static str>,
}

pub struct InstallReview {
    package: Package,
    pub permissions: Vec<PermissionRow>,
}

impl InstallReview {
    pub fn download(url: &str) -> Result<Self> {
        require_person()?;
        ensure!(
            url.split_once("://")
                .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https")),
            "{}",
            words::enter_https_url()
        );
        Ok(Self::new(Package::open(OsStr::new(url))?))
    }

    fn new(package: Package) -> Self {
        let permissions = permission_rows(package.manifest(), |_| false);
        Self {
            package,
            permissions,
        }
    }

    pub fn manifest(&self) -> &Manifest {
        self.package.manifest()
    }

    pub fn source_url(&self) -> Option<String> {
        let mut url = self.package.url()?.clone();
        url.set_query(None);
        url.set_fragment(None);
        Some(url.to_string())
    }

    pub fn commit(&self) -> &str {
        self.package.commit()
    }

    /// Installs with the switched-on permissions. An origin change stops before anything is
    /// written: the result holds the adoption for the user to confirm.
    pub fn install(self, paths: &Paths) -> Result<InstallStep> {
        // Common permissions the user switched on carry over to the adoption; dangerous ones
        // never do, because adoption clears them until they are ticked again.
        let carried = self
            .permissions
            .iter()
            .filter(|row| row.granted && !row.dangerous)
            .map(|row| row.name.clone())
            .collect::<Vec<_>>();
        let permissions = self
            .permissions
            .iter()
            .filter(|row| row.granted)
            .map(|row| row.name.clone())
            .collect::<Vec<_>>();
        match self
            .package
            .install_with_permissions(paths, By::App, &permissions)?
        {
            InstallOutcome::Installed(_) => Ok(InstallStep::Installed),
            InstallOutcome::NeedsAdoption(adoption) => Ok(InstallStep::Adopt(Box::new(
                AdoptionReview::new(*adoption, &carried),
            ))),
        }
    }
}

/// What an install attempt led to.
pub enum InstallStep {
    /// The plugin is installed and its grants are written.
    Installed,
    /// The plugin is installed under another origin: the user must confirm the adoption first.
    Adopt(Box<AdoptionReview>),
}

/// The origin adoption the Plugins window asks the user to confirm. Nothing is written until
/// [`confirm_adoption`] runs; dropping this value cancels it and leaves disk untouched.
pub struct AdoptionReview {
    /// Held until Confirm takes it. `None` once the adoption has run or is running.
    adoption: Option<Adoption>,
    pub name: String,
    pub id: String,
    pub version: String,
    /// The lines above the permissions, from [`adoption_facts`].
    pub facts: Vec<String>,
    /// Dangerous permissions first, then common ones, as in the install review.
    pub permissions: Vec<AdoptionPermission>,
    /// Why the last Confirm failed. Shown in the dialog.
    pub error: Option<String>,
}

/// One permission switch of the adoption dialog.
pub struct AdoptionPermission {
    pub row: PermissionRow,
    /// The scope the permission requests, shown under its name.
    pub scope: Option<String>,
}

impl AdoptionReview {
    /// `carried` names the common permissions the install review had switched on.
    fn new(adoption: Adoption, carried: &[String]) -> Self {
        let manifest = adoption.manifest();
        let info = adoption.info();
        let facts = adoption_facts(info);
        let permissions = permission_rows(manifest, |name| carried.iter().any(|c| c == name))
            .into_iter()
            .map(|row| AdoptionPermission {
                scope: scope_text(manifest, &row.name),
                row,
            })
            .collect();
        Self {
            name: manifest.name.clone(),
            id: info.id.clone(),
            version: info.new_version.clone(),
            facts,
            permissions,
            error: None,
            adoption: Some(adoption),
        }
    }

    /// Whether Confirm can run: the adoption is still held here.
    pub fn can_confirm(&self) -> bool {
        self.adoption.is_some()
    }

    /// Takes the adoption and the permissions to grant: every switched-on permission, the
    /// dangerous ones included only if ticked here. `None` once taken.
    pub fn take_for_adoption(&mut self) -> Option<(Adoption, Vec<String>)> {
        let adoption = self.adoption.take()?;
        let permissions = self
            .permissions
            .iter()
            .filter(|item| item.row.granted && item.row.unavailable.is_none())
            .map(|item| item.row.name.clone())
            .collect();
        Some((adoption, permissions))
    }
}

/// Confirms an adoption with the permissions the dialog holds. The core writes the move and
/// the new grants; on error the caller shows the text.
pub fn confirm_adoption(adoption: Adoption, paths: &Paths, permissions: &[String]) -> Result<()> {
    adoption.adopt_with_permissions(paths, By::App, permissions)?;
    Ok(())
}

/// The facts the adoption dialog shows, in the order the CLI prints them before its prompt:
/// the old and new source, version, commit and module SHA-256, what moves, and the keyring
/// count. Keyring entries are named by state key here, because the core's service name is
/// crate-private.
pub fn adoption_facts(info: &AdoptionInfo) -> Vec<String> {
    let none = words::none();
    let heading = if info.same_path_local {
        words::adoption_heading_local(&info.id)
    } else if info.is_legacy {
        words::adoption_heading_legacy(&info.id)
    } else {
        words::adoption_heading_other(&info.id)
    };
    let moves = &info.moves;
    let mut facts = vec![
        heading,
        words::old_source(&origin_text(&info.old_origin)),
        words::old_version(info.old_version.as_deref().unwrap_or(none)),
        words::old_commit(info.old_commit.as_deref().unwrap_or(none)),
        words::old_module_sha256(info.old_module_sha256.as_deref().unwrap_or(none)),
        words::new_source(&origin_text(&info.new_origin)),
        words::new_version(&info.new_version),
        words::new_commit(&info.new_commit),
        words::new_module_sha256(info.new_module_sha256.as_deref().unwrap_or(none)),
        if moves.in_place {
            words::moves_in_place()
        } else {
            words::moves()
        },
    ];
    facts.push(match (moves.has_storage, moves.in_place) {
        (false, _) => words::storage_none(),
        (true, true) => words::storage_in_place(moves.storage_records, &info.new_key),
        (true, false) => words::storage_moved(moves.storage_records, &info.old_key, &info.new_key),
    });
    facts.push(match (moves.has_settings, moves.in_place) {
        (false, _) => words::settings_none(),
        (true, true) => words::settings_in_place(&info.new_key),
        (true, false) => words::settings_moved(&info.old_key, &info.new_key),
    });
    facts.push(match (moves.has_grants, moves.in_place) {
        (false, _) => words::grants_none(),
        (true, true) => words::grants_in_place(moves.grant_count),
        (true, false) => words::grants_moved(moves.grant_count),
    });
    facts.push(match (moves.secrets_count, moves.in_place) {
        (0, _) => words::secrets_none(),
        (count, true) => words::secrets_in_place(count, &info.new_key),
        (count, false) => words::secrets_moved(count, &info.old_key, &info.new_key),
    });
    facts
}

fn origin_text(origin: &OriginDisplay) -> String {
    match &origin.digest {
        Some(digest) => words::origin_with_digest(&origin.kind, digest),
        None => words::origin_without_digest(&origin.kind),
    }
}

/// The scope a permission requests, shown under its name in the install and adoption dialogs.
pub fn scope_text(manifest: &Manifest, name: &str) -> Option<String> {
    let permissions = &manifest.permissions;
    match name {
        "net" => permissions.net.as_ref().map(|net| {
            words::scope_net(
                &net.hosts.join(", "),
                net.requests_per_minute,
                net.megabytes_per_day,
            )
        }),
        "notes" => permissions
            .notes
            .as_ref()
            .map(|notes| notes.folders.join(", ")),
        "jobs" => permissions
            .jobs
            .as_ref()
            .map(|jobs| words::scope_jobs(&jobs.agents.join(", "), jobs.max_per_day)),
        "files" => permissions
            .files
            .as_ref()
            .map(|files| files.paths.join(", ")),
        "secrets" => manifest
            .secrets
            .as_ref()
            .map(|secrets| secrets.names.keys().cloned().collect::<Vec<_>>().join(", ")),
        _ => None,
    }
}

/// One plugin listed in a marketplace feed. A listing is a source repository and two pins,
/// not an archive, so there is nothing to install from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MarketRow {
    pub id: String,
    pub name: String,
    pub version: String,
    /// The full https link of the source repository.
    pub source: String,
    /// The link without scheme and `.git`, cut to fit one line.
    pub source_text: String,
    /// The first 12 hex digits of the module's SHA-256.
    pub hash: String,
    /// `verified` or `community (unverified)`.
    pub label: &'static str,
}

const SOURCE_TEXT_CHARS: usize = 40;
const HASH_CHARS: usize = 12;

impl MarketRow {
    fn new(channel: Channel, entry: &Entry) -> Self {
        Self {
            id: entry.id.clone(),
            name: entry.name.clone(),
            version: entry.version.clone(),
            source: entry.source.clone(),
            source_text: source_text(&entry.source),
            hash: entry
                .module_sha256
                .get(..HASH_CHARS)
                .unwrap_or(&entry.module_sha256)
                .to_owned(),
            label: client::channel_label(channel),
        }
    }
}

/// The short text of a source link: `github.com/user/repo` for `https://github.com/user/repo.git`.
pub fn source_text(source: &str) -> String {
    let short = source.split_once("://").map_or(source, |(_, rest)| rest);
    let short = short.trim_end_matches('/');
    let short = short.strip_suffix(".git").unwrap_or(short);
    if short.chars().count() <= SOURCE_TEXT_CHARS {
        return short.to_owned();
    }
    let head = short
        .chars()
        .take(SOURCE_TEXT_CHARS - 1)
        .collect::<String>();
    format!("{head}…")
}

/// Why a feed has nothing (new) to show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProblemKind {
    /// This build pins no marketplace key.
    NoKey,
    /// The feed was never refreshed here.
    NoCache,
    /// The download failed, usually because there is no network.
    Offline,
    /// The feed or its cached copy was refused, or the files could not be used.
    Refused,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Problem {
    pub kind: ProblemKind,
    /// The client's own error text.
    pub text: String,
}

impl From<&client::Error> for Problem {
    fn from(error: &client::Error) -> Self {
        let kind = match error {
            client::Error::NoKey => ProblemKind::NoKey,
            client::Error::NoCache(_) => ProblemKind::NoCache,
            client::Error::Fetch { .. } => ProblemKind::Offline,
            _ => ProblemKind::Refused,
        };
        Self {
            kind,
            text: error.to_string(),
        }
    }
}

/// What a tab shows for one feed, from its rows and its last problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    /// Nothing was read yet.
    Pending,
    /// This build pins no key. The text is the client's error.
    NoKey(String),
    /// No copy of the feed is cached and none was fetched.
    NotRefreshed,
    /// No usable copy: the text is the error.
    Failed(String),
    /// A verified copy with no entries.
    Empty {
        published: DateTime<Utc>,
        stale: bool,
        problem: Option<Problem>,
    },
    /// A verified copy with entries.
    Listed {
        published: DateTime<Utc>,
        stale: bool,
        problem: Option<Problem>,
    },
}

impl Status {
    /// The line that stands where the rows would be, when there are none.
    pub fn empty_text(&self) -> Option<String> {
        match self {
            Self::Pending | Self::Listed { .. } => None,
            Self::NoKey(text) | Self::Failed(text) => Some(text.clone()),
            Self::NotRefreshed => Some(words::no_cached_copy().into()),
            Self::Empty { .. } => Some(words::no_plugins_listed().into()),
        }
    }

    /// A warning about the copy on screen: a failed refresh with a cached copy, or an old copy.
    pub fn warning(&self) -> Option<String> {
        let (Self::Empty {
            published,
            stale,
            problem,
        }
        | Self::Listed {
            published,
            stale,
            problem,
        }) = self
        else {
            return None;
        };
        let date = published.format("%Y-%m-%d").to_string();
        match problem {
            Some(problem) if problem.kind == ProblemKind::Offline => {
                Some(words::offline_showing(&date, &problem.text))
            }
            Some(problem) => Some(words::refresh_failed(&problem.text, &date)),
            None if *stale => Some(words::old_copy(&date, &client::MAX_AGE_DAYS.to_string())),
            None => None,
        }
    }
}

/// One feed as the Plugins window shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listing {
    pub channel: Channel,
    pub rows: Vec<MarketRow>,
    /// The signed publication time of the copy on screen.
    pub published: Option<DateTime<Utc>>,
    /// The latest failure, from loading the cached copy or from the last refresh.
    pub problem: Option<Problem>,
    /// When a refresh of this feed last succeeded in this session.
    pub refreshed: Option<DateTime<Utc>>,
}

impl Listing {
    pub fn pending(channel: Channel) -> Self {
        Self {
            channel,
            rows: Vec::new(),
            published: None,
            problem: None,
            refreshed: None,
        }
    }

    fn from_index(index: &Index) -> Self {
        let channel = index.channel();
        Self {
            channel,
            rows: index
                .entries()
                .iter()
                .map(|entry| MarketRow::new(channel, entry))
                .collect(),
            published: Some(index.timestamp()),
            problem: None,
            refreshed: None,
        }
    }

    fn from_cache(channel: Channel, cached: Result<Index, client::Error>) -> Self {
        match cached {
            Ok(index) => Self::from_index(&index),
            Err(error) => Self {
                problem: Some(Problem::from(&error)),
                ..Self::pending(channel)
            },
        }
    }

    /// The state line beside the Refresh button.
    pub fn refresh_line(&self, refreshing: bool) -> String {
        match (refreshing, self.refreshed, self.published) {
            (true, ..) => words::refreshing().into(),
            (false, Some(at), _) => {
                words::last_refreshed(&at.format("%Y-%m-%d %H:%M UTC").to_string())
            }
            (false, None, Some(published)) => {
                words::cached_copy_published(&published.format("%Y-%m-%d").to_string())
            }
            (false, None, None) => words::not_refreshed().into(),
        }
    }

    pub fn status(&self, now: DateTime<Utc>) -> Status {
        match (&self.problem, self.published) {
            (Some(problem), _) if problem.kind == ProblemKind::NoKey => {
                Status::NoKey(problem.text.clone())
            }
            (Some(problem), None) if problem.kind == ProblemKind::NoCache => Status::NotRefreshed,
            (Some(problem), None) => Status::Failed(problem.text.clone()),
            (None, None) => Status::Pending,
            (problem, Some(published)) => {
                let stale = !client::is_fresh(published, now);
                let problem = problem.clone();
                if self.rows.is_empty() {
                    Status::Empty {
                        published,
                        stale,
                        problem,
                    }
                } else {
                    Status::Listed {
                        published,
                        stale,
                        problem,
                    }
                }
            }
        }
    }
}

/// Both feeds, plus the state of the revocation list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Market {
    pub verified: Listing,
    pub community: Listing,
    /// A problem with the revocation list. None when it is fine or was never fetched.
    pub revoked: Option<Problem>,
}

impl Market {
    pub fn pending() -> Self {
        Self {
            verified: Listing::pending(Channel::Verified),
            community: Listing::pending(Channel::Community),
            revoked: None,
        }
    }

    pub fn is_pending(&self) -> bool {
        *self == Self::pending()
    }

    pub fn listing(&self, channel: Channel) -> &Listing {
        match channel {
            Channel::Verified => &self.verified,
            Channel::Community => &self.community,
        }
    }

    /// A feed whose refresh failed keeps the time of the last refresh that worked.
    pub fn keep_refreshed(&mut self, before: &Self) {
        for (now, was) in [
            (&mut self.verified, &before.verified),
            (&mut self.community, &before.community),
        ] {
            now.refreshed = now.refreshed.or(was.refreshed);
        }
    }
}

/// The cached copies, without the network.
pub fn read_market(config: &Config<'_>) -> Market {
    let cached = |channel| Listing::from_cache(channel, client::load_index(config, channel));
    Market {
        verified: cached(Channel::Verified),
        community: cached(Channel::Community),
        revoked: client::load_revocations(config)
            .err()
            .map(|error| Problem::from(&error)),
    }
}

/// What a refresh found.
pub struct Refreshed {
    pub market: Market,
    /// Installed plugins the revocation list banned, each with the signed reason.
    pub quarantined: Vec<(String, String)>,
    /// Why the grants of banned plugins could not be removed.
    pub quarantine_error: Option<String>,
    /// Why the leases of the other installed plugins could not be renewed.
    pub renew_error: Option<String>,
}

/// Fetch the three feeds, keep the verified copies, remove the grants of installed plugins
/// that the revocation list bans and renew the lease of the others. A feed that fails keeps
/// its cached copy on screen with the error beside it.
pub fn refresh_market(
    paths: &Paths,
    config: &Config<'_>,
    fetch: &dyn Fetch,
    now: DateTime<Utc>,
) -> Refreshed {
    let report = match client::refresh(config, fetch, now) {
        Ok(report) => report,
        Err(error) => {
            // Nothing could be tried: no key, a bad base or an unusable folder.
            let problem = Problem::from(&error);
            let mut market = read_market(config);
            for listing in [&mut market.verified, &mut market.community] {
                listing.problem = Some(problem.clone());
            }
            market.revoked = Some(problem);
            return Refreshed {
                market,
                quarantined: Vec::new(),
                quarantine_error: None,
                renew_error: None,
            };
        }
    };
    let listing = |channel, result: &Result<Index, client::Error>| match result {
        Ok(index) => Listing {
            refreshed: Some(now),
            ..Listing::from_index(index)
        },
        Err(error) => Listing {
            problem: Some(Problem::from(error)),
            ..Listing::from_cache(channel, client::load_index(config, channel))
        },
    };
    let market = Market {
        verified: listing(Channel::Verified, &report.verified),
        community: listing(Channel::Community, &report.community),
        revoked: report.revoked.as_ref().err().map(Problem::from),
    };
    let (quarantined, quarantine_error) = match &report.revoked {
        Ok(list) => match client::quarantine_installed(paths, list) {
            Ok(done) => (done, None),
            Err(error) => (Vec::new(), Some(format!("{error:#}"))),
        },
        Err(_) => (Vec::new(), None),
    };
    // Only a list fetched and verified just now counts as a check. Banned plugins are skipped.
    let renew_error = report.revoked.as_ref().ok().and_then(|list| {
        client::renew_installed(paths, list, now)
            .err()
            .map(|error| format!("{error:#}"))
    });
    Refreshed {
        market,
        quarantined,
        quarantine_error,
        renew_error,
    }
}

/// [`read_market`] for the user's own market folder and this build's pinned keys.
pub fn read_user_market() -> Result<Market> {
    let dir = Paths::user()?.market();
    Ok(read_market(&Config::standard(&dir)))
}

/// [`refresh_market`] over the network, for the user's own market folder and this build's
/// pinned keys. Also reads the installed plugins as they are after the refresh.
pub fn refresh_user_market(now: DateTime<Utc>) -> Result<(Refreshed, Result<PluginRows>)> {
    let paths = Paths::user()?;
    let dir = paths.market();
    let refreshed = refresh_market(&paths, &Config::standard(&dir), &client::Curl, now);
    let rows = read_rows(&paths, now);
    Ok((refreshed, rows))
}

/// The one line in My plugins after a refresh quarantined installed plugins.
pub fn revoked_notice(quarantined: &[(String, String)]) -> Option<String> {
    if quarantined.is_empty() {
        return None;
    }
    let ids = quarantined
        .iter()
        .map(|(id, _)| id.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    Some(words::revoked_notice(&ids))
}

pub fn require_person() -> Result<()> {
    ensure!(
        std::env::var_os("ROOMIA_ROLE").is_none(),
        "{}",
        words::require_person()
    );
    Ok(())
}

pub fn run_installed(
    id: &str,
    room: Option<&Path>,
    roomia: Option<&Path>,
    requests: ApprovalSender,
) -> Result<()> {
    require_person()?;
    let paths = Paths::user()?;
    let (dir, manifest) = install::current(&paths, id)?;
    let host = plugin_host(roomia)?;
    let log_dir = broker::default_log_dir().context(words::no_activity_log())?;
    let room = room
        .filter(|_| grants::declared(&manifest, "room-status"))
        .and_then(|path| Room::open(path).ok());
    let approver = AppApprover::new(requests, manifest.id.clone(), manifest.name.clone());
    broker::run_in_room_with_approver(
        &host,
        &dir,
        manifest,
        &paths,
        &log_dir,
        room,
        Some(Arc::new(approver)),
    )
}

fn plugin_host(roomia: Option<&Path>) -> Result<PathBuf> {
    let name = platform_fs::executable_name("roomia-plugin-host");
    let app = env::current_exe().ok();
    let path = env::var_os("PATH");
    app.as_deref()
        .into_iter()
        .chain(roomia)
        .map(|exe| exe.with_file_name(name.as_ref()))
        .chain(
            path.iter()
                .flat_map(env::split_paths)
                .map(|dir| dir.join(name.as_ref())),
        )
        .find(|file| {
            file.metadata()
                .is_ok_and(|meta| platform_fs::is_executable(file, &meta))
        })
        .context(words::no_host())?
        .canonicalize()
        .context(words::resolve_host())
}

pub fn read_rows(paths: &Paths, now: DateTime<Utc>) -> Result<PluginRows> {
    let installed = install::list(paths).context(words::read_installed())?;
    let grants = Grants::read(&paths.grants()).context(words::read_grants())?;
    Ok(PluginRows {
        readable: rows(installed.plugins, &grants, now),
        broken: installed.broken,
    })
}

fn rows(installed: Vec<Manifest>, grants: &Grants, now: DateTime<Utc>) -> Vec<PluginRow> {
    installed
        .into_iter()
        .map(|manifest| PluginRow {
            permissions: permission_rows(&manifest, |name| grants.is_granted(&manifest, name, now)),
            lease_expired: grants.lease_expired(&manifest, now),
            manifest: Arc::new(manifest),
        })
        .collect()
}

fn permission_rows(manifest: &Manifest, granted: impl Fn(&str) -> bool) -> Vec<PermissionRow> {
    // Keep rows for declared permissions that the broker does not support yet.
    manifest
        .permissions
        .dangerous
        .iter()
        .map(|name| (name, true))
        .chain(manifest.permissions.common.iter().map(|name| (name, false)))
        .map(|(name, dangerous)| PermissionRow {
            name: name.clone(),
            dangerous,
            granted: granted(name),
            unavailable: (!grants::declared(manifest, name)).then_some(match name.as_str() {
                "notes" | "jobs" | "files" => words::unavailable_pending_review(),
                "data" => words::available_step_1(),
                "surface" => words::available_step_2(),
                "ui.tab" | "ui.command" | "ui.status" => words::available_step_3(),
                _ => words::unavailable_in_version(),
            }),
        })
        .collect()
}

pub fn set_permission(
    paths: &Paths,
    shown: &Manifest,
    permission: &str,
    enabled: bool,
    now: DateTime<Utc>,
) -> Result<()> {
    ensure!(
        grants::declared(shown, permission),
        "{}",
        words::not_declared(&shown.id, permission)
    );
    if enabled {
        let (dir, current) =
            install::current(paths, &shown.id).context(words::read_installed_plugin())?;
        ensure!(
            current.version == shown.version
                && current.origin() == shown.origin()
                && current.module_sha256 == shown.module_sha256
                && grants::declared(&current, permission)
                && grants::requested_scope(&current, permission).to_string()
                    == grants::requested_scope(shown, permission).to_string(),
            "{}",
            words::changed_on_disk(&shown.id)
        );
        broker::verified_component(&dir, &current).context(words::verify_module())?;
    }
    Grants::update(&paths.grants(), |grants| {
        change_permission(grants, shown, permission, enabled, now)
    })
    .context(words::update_grants())
}

fn change_permission(
    grants: &mut Grants,
    manifest: &Manifest,
    permission: &str,
    enabled: bool,
    now: DateTime<Utc>,
) -> Result<()> {
    if enabled {
        grants.grant(manifest, permission, By::App, now)?;
    } else {
        grants.revoke(manifest, Some(permission));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};
    use roomia_plugin::install::AdoptionMoves;
    use std::{
        cell::{Cell, RefCell},
        collections::BTreeMap,
        fs,
    };

    const MANIFEST: &str = r#"
schema = 1
id = "test-plugin"
name = "Test plugin"
version = "1.0.0"
kind = "plugin"
description = "Fixture for the Plugins window"
code_license = "MIT"
api = "0.1"
platforms = ["linux", "windows", "macos"]
module = "plugin.wasm"
module_sha256 = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"

[permissions]
common = ["settings"]
dangerous = ["net", "notes"]

[permissions.net]
hosts = ["example.com"]
requests_per_minute = 10
megabytes_per_day = 1

[permissions.notes]
folders = ["docs"]
"#;

    /// The readable rows alone, for the tests with no broken plugin.
    fn read_rows(paths: &Paths, now: DateTime<Utc>) -> Result<Vec<PluginRow>> {
        super::read_rows(paths, now).map(|rows| rows.readable)
    }

    #[test]
    fn a_broken_plugin_is_reported_beside_the_readable_rows() {
        let (_root, paths) = installed_plugin();
        fs::create_dir_all(paths.plugins.join("gone/1.0.0")).unwrap();
        let rows = super::read_rows(&paths, Utc::now()).unwrap();
        assert_eq!(rows.readable.len(), 1);
        assert_eq!(rows.broken.len(), 1);
        assert_eq!(rows.broken[0].id, "gone");
        assert!(!rows.broken[0].reason.is_empty());
    }

    fn installed_plugin() -> (tempfile::TempDir, Paths) {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::from_roots(&root.path().join("data"), &root.path().join("config"));
        let folder = paths.plugins.join("test-plugin/1.0.0");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("manifest.toml"), MANIFEST).unwrap();
        fs::write(folder.join("plugin.wasm"), b"").unwrap();
        (root, paths)
    }

    fn review_source() -> tempfile::TempDir {
        let source = tempfile::tempdir().unwrap();
        fs::write(source.path().join("manifest.toml"), MANIFEST).unwrap();
        fs::write(source.path().join("plugin.wasm"), b"").unwrap();
        fs::write(
            source.path().join(".roomia-pin.toml"),
            concat!(
                "commit = '1234567890123456789012345678901234567890'\n",
                "module_sha256 = 'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855'\n",
            ),
        )
        .unwrap();
        source
    }

    #[test]
    fn review_rows_put_dangerous_permissions_first_with_switches_off() {
        let source = review_source();
        let review = InstallReview::new(Package::open(source.path().as_os_str()).unwrap());
        let switches = review
            .permissions
            .iter()
            .map(|row| (row.name.as_str(), row.dangerous, row.granted))
            .collect::<Vec<_>>();
        assert_eq!(
            switches,
            [
                ("net", true, false),
                ("notes", true, false),
                ("settings", false, false),
            ]
        );
    }

    #[test]
    fn review_install_writes_only_enabled_grants() {
        let source = review_source();
        for enabled in [None, Some("net"), Some("settings")] {
            let root = tempfile::tempdir().unwrap();
            let paths = Paths::from_roots(&root.path().join("data"), &root.path().join("config"));
            let mut review = InstallReview::new(Package::open(source.path().as_os_str()).unwrap());
            for row in &mut review.permissions {
                row.granted = enabled == Some(row.name.as_str());
            }
            review.install(&paths).unwrap();
            let installed = paths.plugins.join("test-plugin/1.0.0");
            for path in [installed.clone(), installed.join("plugin.wasm")] {
                assert!(fs::metadata(path).unwrap().permissions().readonly());
            }
            let rows = read_rows(&paths, Utc::now()).unwrap();
            assert_eq!(rows[0].manifest.id, "test-plugin");
            let granted = rows[0]
                .permissions
                .iter()
                .filter(|row| row.granted)
                .map(|row| row.name.as_str())
                .collect::<Vec<_>>();
            assert_eq!(granted.as_slice(), enabled.as_slice());
            let grants = fs::read_to_string(paths.grants()).unwrap();
            assert_eq!(
                grants.matches("by = \"app\"").count(),
                enabled.as_slice().len()
            );
            assert_eq!(grants.matches("by = ").count(), enabled.as_slice().len());
            install::remove(&paths, "test-plugin").unwrap();
        }
    }

    #[test]
    fn reads_rows_from_an_installed_plugin_folder() {
        let (_root, paths) = installed_plugin();
        let rows = read_rows(&paths, Utc::now()).unwrap();
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.manifest.name, "Test plugin");
        assert_eq!(row.manifest.version, "1.0.0");
        assert_eq!(row.manifest.id, "test-plugin");
        assert_eq!(row.permissions.len(), 3);
        assert!(row.permissions.iter().all(|permission| !permission.granted));
    }

    #[test]
    fn switch_grants_and_revokes_on_disk() {
        let (_root, paths) = installed_plugin();
        let now = Utc::now();
        let rows = read_rows(&paths, now).unwrap();
        let manifest = &rows[0].manifest;
        set_permission(&paths, manifest, "net", true, now).unwrap();
        assert!(read_rows(&paths, now).unwrap()[0].permissions[0].granted);
        assert!(
            Grants::read(&paths.grants())
                .unwrap()
                .is_granted(manifest, "net", now)
        );
        assert!(
            fs::read_to_string(paths.grants())
                .unwrap()
                .contains("by = \"app\"")
        );
        set_permission(&paths, manifest, "net", false, now).unwrap();
        assert!(!read_rows(&paths, now).unwrap()[0].permissions[0].granted);
        assert!(
            !Grants::read(&paths.grants())
                .unwrap()
                .is_granted(manifest, "net", now)
        );
    }

    #[test]
    fn dangerous_permissions_come_first() {
        let (_root, paths) = installed_plugin();
        let rows = read_rows(&paths, Utc::now()).unwrap();
        let permissions = rows[0]
            .permissions
            .iter()
            .map(|permission| (permission.name.as_str(), permission.dangerous))
            .collect::<Vec<_>>();
        assert_eq!(
            permissions,
            [("net", true), ("notes", true), ("settings", false)]
        );
    }

    #[test]
    fn unavailable_permissions_are_disabled_with_a_reason() {
        let (_root, paths) = installed_plugin();
        let now = Utc::now();
        let rows = read_rows(&paths, now).unwrap();
        let notes = &rows[0].permissions[1];
        assert_eq!(notes.name, "notes");
        assert!(!notes.granted);
        assert_eq!(notes.unavailable, Some("Unavailable pending review"));
        assert!(set_permission(&paths, &rows[0].manifest, "notes", true, now).is_err());
        assert!(!paths.grants().exists());
    }

    const HASH: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    fn entry_text() -> String {
        format!(
            "[[entries]]\nid = 'hello'\nname = 'Hello'\nversion = '1.0.0'\n\
             source = 'https://github.com/example/hello.git'\n\
             commit = 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'\nmodule_sha256 = '{HASH}'\n"
        )
    }

    fn signer() -> SigningKey {
        SigningKey::from_bytes(&[9; 32])
    }

    fn stamp(time: DateTime<Utc>) -> String {
        time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    }

    fn index_text(channel: &str, entries: &str, time: DateTime<Utc>) -> String {
        format!(
            "channel = '{channel}'\ngenerated = 1\ntimestamp = '{}'\n{entries}",
            stamp(time)
        )
    }

    fn list_text(id: &str, time: DateTime<Utc>) -> String {
        format!(
            "generated = 1\ntimestamp = '{}'\n[[revocations]]\nid = '{id}'\nreason = 'withdrawn'\n",
            stamp(time)
        )
    }

    /// A fake server of signed files, and a count of the downloads asked for.
    #[derive(Default)]
    struct Server {
        files: RefCell<BTreeMap<String, Vec<u8>>>,
        asked: Cell<usize>,
        offline: Cell<bool>,
    }

    impl Server {
        fn put(&self, name: &str, text: &str, signer: &SigningKey) {
            let mut files = self.files.borrow_mut();
            files.insert(name.into(), text.as_bytes().to_vec());
            files.insert(
                format!("{name}.sig"),
                signer.sign(text.as_bytes()).to_bytes().to_vec(),
            );
        }

        fn publish(&self, time: DateTime<Utc>, revoked_id: &str) {
            let entries = entry_text();
            self.put(
                "verified.toml",
                &index_text("verified", &entries, time),
                &signer(),
            );
            self.put(
                "community.toml",
                &index_text("community", &entries, time),
                &signer(),
            );
            self.put("revoked.toml", &list_text(revoked_id, time), &signer());
        }
    }

    impl Fetch for Server {
        fn fetch(&self, url: &url::Url) -> Result<Vec<u8>> {
            self.asked.set(self.asked.get() + 1);
            ensure!(!self.offline.get(), "network is unreachable");
            let name = url.path().strip_prefix("/plugins/").unwrap_or("?");
            self.files.borrow().get(name).cloned().context("404")
        }
    }

    fn market_paths() -> (tempfile::TempDir, Paths) {
        let root = tempfile::tempdir().unwrap();
        let paths = Paths::from_roots(&root.path().join("data"), &root.path().join("config"));
        (root, paths)
    }

    fn test_keys() -> [[u8; 32]; 1] {
        [signer().verifying_key().to_bytes()]
    }

    fn config<'a>(keys: &'a [[u8; 32]], dir: &'a Path) -> Config<'a> {
        Config {
            keys,
            base: client::DEFAULT_BASE,
            dir,
        }
    }

    #[test]
    fn market_rows_carry_the_listing_fields_and_labels() {
        let (_root, paths) = market_paths();
        let (dir, keys, now) = (paths.market(), test_keys(), Utc::now());
        let server = Server::default();
        server.publish(now, "nobody");
        let done = refresh_market(&paths, &config(&keys, &dir), &server, now);
        assert_eq!(
            done.market.verified.rows,
            [MarketRow {
                id: "hello".into(),
                name: "Hello".into(),
                version: "1.0.0".into(),
                source: "https://github.com/example/hello.git".into(),
                source_text: "github.com/example/hello".into(),
                hash: "0123456789ab".into(),
                label: "verified",
            }]
        );
        assert_eq!(
            done.market.community.rows[0].label,
            "community (unverified)"
        );
        assert_eq!(done.market.verified.refreshed, Some(now));
        assert_eq!(
            done.market.verified.refresh_line(false),
            format!("Last refreshed {}", now.format("%Y-%m-%d %H:%M UTC"))
        );
        assert_eq!(done.market.verified.refresh_line(true), "Refreshing…");
        let status = done.market.verified.status(now);
        assert!(matches!(
            status,
            Status::Listed {
                problem: None,
                stale: false,
                ..
            }
        ));
        assert_eq!(status.warning(), None);
        assert_eq!(status.empty_text(), None);
        assert!(done.quarantined.is_empty() && done.quarantine_error.is_none());
        assert_eq!(done.market.revoked, None);
    }

    #[test]
    fn the_cached_copy_loads_offline_without_a_refresh_time() {
        let (_root, paths) = market_paths();
        let (dir, keys, now) = (paths.market(), test_keys(), Utc::now());
        let server = Server::default();
        server.publish(now, "nobody");
        let done = refresh_market(&paths, &config(&keys, &dir), &server, now);
        let asked = server.asked.get();
        let cached = read_market(&config(&keys, &dir));
        assert_eq!(server.asked.get(), asked);
        assert_eq!(cached.verified.rows, done.market.verified.rows);
        assert_eq!(cached.community.rows, done.market.community.rows);
        assert_eq!(cached.verified.refreshed, None);
        assert!(
            cached
                .verified
                .refresh_line(false)
                .starts_with("Cached copy published ")
        );
        assert!(matches!(cached.verified.status(now), Status::Listed { .. }));
    }

    #[test]
    fn a_build_without_a_key_shows_the_client_error_and_asks_nothing() {
        let (_root, paths) = market_paths();
        let (dir, now) = (paths.market(), Utc::now());
        let server = Server::default();
        server.publish(now, "nobody");
        let expected = client::Error::NoKey.to_string();
        let done = refresh_market(&paths, &config(&[], &dir), &server, now);
        assert_eq!(server.asked.get(), 0);
        for listing in [&done.market.verified, &done.market.community] {
            let status = listing.status(now);
            assert_eq!(status, Status::NoKey(expected.clone()));
            assert_eq!(status.empty_text(), Some(expected.clone()));
            assert!(listing.rows.is_empty());
        }
        let offline = read_market(&config(&[], &dir));
        assert_eq!(offline.verified.status(now), Status::NoKey(expected));
    }

    #[test]
    fn an_empty_feed_says_so() {
        let (_root, paths) = market_paths();
        let (dir, keys, now) = (paths.market(), test_keys(), Utc::now());
        let server = Server::default();
        server.publish(now, "nobody");
        server.put(
            "verified.toml",
            &index_text("verified", "entries = []\n", now),
            &signer(),
        );
        let done = refresh_market(&paths, &config(&keys, &dir), &server, now);
        let status = done.market.verified.status(now);
        assert!(matches!(status, Status::Empty { problem: None, .. }));
        assert_eq!(
            status.empty_text().as_deref(),
            Some("No plugins are listed in this feed yet.")
        );
        assert_eq!(status.warning(), None);
        assert_eq!(done.market.community.rows.len(), 1);
    }

    #[test]
    fn a_feed_never_refreshed_asks_for_a_refresh() {
        let (_root, paths) = market_paths();
        let (dir, keys, now) = (paths.market(), test_keys(), Utc::now());
        let cached = read_market(&config(&keys, &dir));
        assert_eq!(cached.verified.status(now), Status::NotRefreshed);
        assert_eq!(cached.community.status(now), Status::NotRefreshed);
        assert_eq!(cached.revoked, None);
        assert!(
            Status::NotRefreshed
                .empty_text()
                .is_some_and(|text| text.contains("Press Refresh"))
        );
        assert_eq!(Market::pending().verified.status(now), Status::Pending);
        assert_eq!(Status::Pending.empty_text(), None);
    }

    #[test]
    fn a_refresh_that_cannot_download_and_has_no_copy_shows_the_error() {
        let (_root, paths) = market_paths();
        let (dir, keys, now) = (paths.market(), test_keys(), Utc::now());
        let server = Server::default();
        server.offline.set(true);
        let done = refresh_market(&paths, &config(&keys, &dir), &server, now);
        let Status::Failed(text) = done.market.verified.status(now) else {
            panic!("expected a failure");
        };
        assert!(text.contains("could not fetch") && text.contains("network is unreachable"));
        assert_eq!(
            done.market.revoked.as_ref().map(|problem| problem.kind),
            Some(ProblemKind::Offline)
        );
        assert_eq!(done.market.verified.refreshed, None);
    }

    #[test]
    fn offline_with_a_cached_copy_keeps_the_rows_and_the_last_refresh_time() {
        let (_root, paths) = market_paths();
        let (dir, keys, now) = (paths.market(), test_keys(), Utc::now());
        let server = Server::default();
        server.publish(now, "nobody");
        let first = refresh_market(&paths, &config(&keys, &dir), &server, now);
        server.offline.set(true);
        let later = now + chrono::TimeDelta::minutes(5);
        let mut second = refresh_market(&paths, &config(&keys, &dir), &server, later);
        second.market.keep_refreshed(&first.market);
        let listing = &second.market.verified;
        assert_eq!(listing.rows, first.market.verified.rows);
        assert_eq!(listing.refreshed, Some(now));
        let status = listing.status(later);
        assert!(matches!(
            status,
            Status::Listed {
                problem: Some(Problem {
                    kind: ProblemKind::Offline,
                    ..
                }),
                ..
            }
        ));
        let warning = status.warning().unwrap();
        assert!(warning.starts_with("Offline. Showing the cached copy published "));
        assert!(warning.contains("network is unreachable"));
    }

    #[test]
    fn a_refused_feed_keeps_its_cached_copy_and_shows_the_reason() {
        let (_root, paths) = market_paths();
        let (dir, keys, now) = (paths.market(), test_keys(), Utc::now());
        let server = Server::default();
        server.publish(now, "nobody");
        refresh_market(&paths, &config(&keys, &dir), &server, now);
        let wrong = SigningKey::from_bytes(&[7; 32]);
        server.put(
            "community.toml",
            &index_text("community", &entry_text(), now),
            &wrong,
        );
        let done = refresh_market(&paths, &config(&keys, &dir), &server, now);
        assert_eq!(done.market.verified.problem, None);
        let community = &done.market.community;
        assert_eq!(community.rows.len(), 1);
        assert_eq!(
            community.problem.as_ref().map(|problem| problem.kind),
            Some(ProblemKind::Refused)
        );
        let warning = community.status(now).warning().unwrap();
        assert!(warning.starts_with("Refresh failed: the community feed was refused"));
        assert!(warning.contains("Showing the cached copy published "));
    }

    #[test]
    fn an_old_cached_copy_is_flagged() {
        let (_root, paths) = market_paths();
        let (dir, keys, now) = (paths.market(), test_keys(), Utc::now());
        let server = Server::default();
        server.publish(now, "nobody");
        let done = refresh_market(&paths, &config(&keys, &dir), &server, now);
        let old = now + chrono::TimeDelta::days(client::MAX_AGE_DAYS + 6);
        let status = done.market.verified.status(old);
        assert!(matches!(status, Status::Listed { stale: true, .. }));
        assert!(
            status
                .warning()
                .is_some_and(|text| text.contains("over 14 days ago"))
        );
    }

    #[test]
    fn a_failed_revocation_feed_does_not_hide_the_listings() {
        let (_root, paths) = market_paths();
        let (dir, keys, now) = (paths.market(), test_keys(), Utc::now());
        let server = Server::default();
        server.publish(now, "nobody");
        server.files.borrow_mut().remove("revoked.toml");
        let done = refresh_market(&paths, &config(&keys, &dir), &server, now);
        assert_eq!(done.market.verified.rows.len(), 1);
        assert!(done.market.revoked.is_some());
        assert!(done.quarantined.is_empty());
    }

    #[test]
    fn a_refresh_quarantines_a_revoked_installed_plugin_and_names_it() {
        let (_root, paths) = installed_plugin();
        let now = Utc::now();
        let manifest = read_rows(&paths, now).unwrap().remove(0).manifest;
        set_permission(&paths, &manifest, "net", true, now).unwrap();
        assert!(read_rows(&paths, now).unwrap()[0].permissions[0].granted);
        let (dir, keys) = (paths.market(), test_keys());
        let server = Server::default();
        server.publish(now, "test-plugin");
        let done = refresh_market(&paths, &config(&keys, &dir), &server, now);
        assert_eq!(
            done.quarantined,
            [("test-plugin".to_owned(), "withdrawn".to_owned())]
        );
        assert_eq!(done.quarantine_error, None);
        assert!(!read_rows(&paths, now).unwrap()[0].permissions[0].granted);
        assert_eq!(
            revoked_notice(&done.quarantined).as_deref(),
            Some("Revoked in the marketplace: test-plugin. All their grants were removed.")
        );
    }

    #[test]
    fn a_refresh_renews_the_lease_of_an_installed_plugin_that_is_not_revoked() {
        let (_root, paths) = installed_plugin();
        let now = Utc::now();
        let old = now - chrono::TimeDelta::days(10);
        let manifest = read_rows(&paths, old).unwrap().remove(0).manifest;
        for permission in ["net", "settings"] {
            set_permission(&paths, &manifest, permission, true, old).unwrap();
        }
        let granted = |row: &PluginRow| {
            row.permissions
                .iter()
                .filter(|permission| permission.granted)
                .map(|permission| permission.name.clone())
                .collect::<Vec<_>>()
        };
        // The expired lease turns off the dangerous permission only.
        let before = read_rows(&paths, now).unwrap().remove(0);
        assert!(before.lease_expired);
        assert_eq!(granted(&before), ["settings"]);

        let (dir, keys) = (paths.market(), test_keys());
        let server = Server::default();
        // Without a verified revocation list nothing is renewed.
        server.offline.set(true);
        refresh_market(&paths, &config(&keys, &dir), &server, now);
        assert!(read_rows(&paths, now).unwrap()[0].lease_expired);

        server.offline.set(false);
        server.publish(now, "nobody");
        let done = refresh_market(&paths, &config(&keys, &dir), &server, now);
        assert_eq!(done.renew_error, None);
        let after = read_rows(&paths, now).unwrap().remove(0);
        assert!(!after.lease_expired);
        assert_eq!(granted(&after), ["net", "settings"]);
    }

    #[test]
    fn the_revoked_notice_lists_every_id_and_is_absent_when_none() {
        assert_eq!(revoked_notice(&[]), None);
        let hits = [
            ("a".to_owned(), "x".to_owned()),
            ("b".to_owned(), "y".to_owned()),
        ];
        assert_eq!(
            revoked_notice(&hits).as_deref(),
            Some("Revoked in the marketplace: a, b. All their grants were removed.")
        );
    }

    #[test]
    fn source_text_drops_the_scheme_and_git_suffix_and_cuts_long_links() {
        assert_eq!(
            source_text("https://github.com/example/hello.git"),
            "github.com/example/hello"
        );
        assert_eq!(source_text("https://example.test/a/b/"), "example.test/a/b");
        let long = format!("https://example.test/{}", "x".repeat(80));
        let short = source_text(&long);
        assert_eq!(short.chars().count(), SOURCE_TEXT_CHARS);
        assert!(short.starts_with("example.test/xxx") && short.ends_with('…'));
    }

    fn moving_info() -> AdoptionInfo {
        AdoptionInfo {
            id: "hello".into(),
            old_origin: OriginDisplay {
                raw: "https://example.test/a".into(),
                kind: "git".into(),
                digest: Some("abc123".into()),
            },
            new_origin: OriginDisplay {
                raw: "https://example.test/b".into(),
                kind: "git".into(),
                digest: None,
            },
            old_key: "hello".into(),
            new_key: "hello-new".into(),
            old_version: Some("1.0.0".into()),
            new_version: "1.1.0".into(),
            old_commit: Some("aaaa".into()),
            new_commit: "bbbb".into(),
            old_module_sha256: None,
            new_module_sha256: Some("cccc".into()),
            old_adopted_from: None,
            is_legacy: false,
            same_path_local: false,
            moves: AdoptionMoves {
                has_storage: true,
                storage_records: 2,
                has_settings: false,
                has_grants: true,
                grant_count: 3,
                in_place: false,
                secrets_count: 2,
            },
        }
    }

    #[test]
    fn adoption_facts_show_both_origins_and_what_moves() {
        assert_eq!(
            adoption_facts(&moving_info()),
            [
                "hello is already installed from a different origin.",
                "Old source: kind=git digest=abc123",
                "Old version: 1.0.0",
                "Old commit: aaaa",
                "Old module SHA-256: (none)",
                "New source: kind=git (no digest)",
                "New version: 1.1.0",
                "New commit: bbbb",
                "New module SHA-256: cccc",
                "What moves:",
                "Storage records: 2 record(s) (plugin-data/hello -> plugin-data/hello-new)",
                "Settings file: none",
                "Grants: 3 grant(s) re-keyed in grants.toml (dangerous permissions require re-confirmation)",
                "Keyring secrets: 2 entry(ies) of hello moved to hello-new, each old entry deleted only after its copy is stored",
            ]
        );
    }

    #[test]
    fn adoption_facts_say_what_stays_in_place_for_a_local_folder() {
        let mut info = moving_info();
        info.same_path_local = true;
        info.old_key = info.new_key.clone();
        info.moves = AdoptionMoves {
            has_storage: true,
            storage_records: 1,
            has_settings: true,
            has_grants: true,
            grant_count: 2,
            in_place: true,
            secrets_count: 0,
        };
        let facts = adoption_facts(&info);
        assert_eq!(
            facts[0],
            "Existing local state for hello does not belong to an installed pin."
        );
        assert!(facts.contains(&"What is adopted in place:".to_owned()));
        assert!(
            facts.contains(
                &"Storage records: 1 record(s) (kept in plugin-data/hello-new)".to_owned()
            )
        );
        assert!(facts.contains(&"Settings file: kept at plugins/hello-new.toml".to_owned()));
        assert!(
            facts.contains(
                &"Grants: 2 existing grant(s) (dangerous permissions require re-confirmation)"
                    .to_owned()
            )
        );
        assert!(facts.contains(&"Keyring secrets: none".to_owned()));

        info.moves.secrets_count = 1;
        assert_eq!(
            adoption_facts(&info).last().unwrap(),
            "Keyring secrets: 1 entry(ies) (kept under hello-new); this plugin can read the ones it declares"
        );
    }

    #[test]
    fn a_legacy_install_says_its_first_origin_is_adopted_one_way() {
        let mut info = moving_info();
        info.is_legacy = true;
        info.old_origin = OriginDisplay {
            raw: "legacy".into(),
            kind: "legacy".into(),
            digest: None,
        };
        info.old_version = None;
        info.moves = AdoptionMoves {
            has_storage: false,
            storage_records: 0,
            has_settings: false,
            has_grants: false,
            grant_count: 0,
            in_place: false,
            secrets_count: 0,
        };
        let facts = adoption_facts(&info);
        assert_eq!(
            facts[0],
            "Legacy install of hello will adopt its first origin (one-way)."
        );
        assert_eq!(facts[1], "Old source: kind=legacy (no digest)");
        assert_eq!(facts[2], "Old version: (none)");
        assert!(facts.contains(&"Storage records: none".to_owned()));
        assert!(facts.contains(&"Settings file: none".to_owned()));
        assert!(facts.contains(&"Grants: none".to_owned()));
        assert!(facts.contains(&"Keyring secrets: none".to_owned()));
    }
}
