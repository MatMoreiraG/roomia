//! Read and validate a plugin manifest before its package is installed or loaded.

use std::{
    borrow::Cow,
    collections::HashSet,
    fmt,
    fs::{self, File},
    io::{self, Read},
    path::{Path, PathBuf},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use roomia_core::toml_diagnostic::{line_of, nearest_key};
use semver::Version;
use toml_edit::{Document, Item, Table, TableLike};
use url::{Host, Url};

use crate::spdx;

pub const FILE_NAME: &str = "manifest.toml";
pub const MAX_BYTES: usize = 64 * 1024;

/// The only target a plugin is built for.
/// Longest name of a plugin or an author.
const MAX_NAME_CHARS: usize = 64;
const MAX_AUTHORS: usize = 16;
const PLAIN: &str = "Use no control or text direction characters.";
const TARGET: &str = "wasm32-unknown-unknown";
/// Accepted by earlier Roomia versions although the runtime never offered WASI.
const WASI_TARGET: &str = "wasm32-wasip2";
const PLATFORMS: &[&str] = &["linux", "windows", "macos"];
pub(crate) const COMMON: &[&str] = &[
    "settings",
    "storage",
    "timer",
    "room-status",
    "data",
    "surface",
    "ui.tab",
    "ui.command",
    "ui.status",
];
pub(crate) const DANGEROUS: &[&str] = &["net", "notes", "jobs", "files"];
const NEVER: &[&str] = &["logins", "renderer", "process", "room-config"];
/// The permission and manifest table of the plugin secrets that Roomia no longer has.
pub(crate) const REMOVED_SECRETS: &str = "secrets";
const SECRETS_REMEDY: &str = "Roomia never reads or keeps a login, key or token. Remove the \
                              secrets permission and the [secrets] table.";
pub(crate) const DEFAULT_LEASE_DAYS: u64 = 3;
pub(crate) const LEGACY_ORIGIN: &str = "legacy";

#[derive(Debug)]
pub struct Manifest {
    pub schema: u64,
    pub id: String,
    // Only the installer and the installed pin can set this identity.
    pub(crate) origin: String,
    pub name: String,
    pub version: String,
    pub kind: String,
    pub description: String,
    pub authors: Vec<String>,
    pub code_license: String,
    pub homepage: Option<String>,
    pub source: Option<String>,
    pub api: String,
    pub min_roomia: Option<String>,
    pub platforms: Vec<String>,
    pub lease_days: u64,
    pub module: Option<String>,
    pub module_sha256: Option<String>,
    pub build: Option<Build>,
    pub permissions: Permissions,
    pub limits: Limits,
    pub settings: Option<Table>,
    pub data: Option<Data>,
    pub provides: Option<Provides>,
    pub surface: Option<Surface>,
    pub paid: Option<Paid>,
}

#[derive(Debug)]
pub struct Build {
    pub rev: String,
    pub toolchain: String,
    pub target: String,
    pub command: String,
    pub output: String,
}

#[derive(Debug, Default)]
pub struct Permissions {
    pub common: Vec<String>,
    pub dangerous: Vec<String>,
    pub net: Option<Net>,
    pub notes: Option<Notes>,
    pub jobs: Option<Jobs>,
    pub files: Option<Files>,
}

#[derive(Debug)]
pub struct Net {
    pub hosts: Vec<String>,
    pub requests_per_minute: u64,
    pub megabytes_per_day: u64,
}

#[derive(Debug)]
pub struct Notes {
    pub folders: Vec<String>,
}

#[derive(Debug)]
pub struct Jobs {
    pub agents: Vec<String>,
    pub max_per_day: u64,
}

#[derive(Debug)]
pub struct Files {
    pub paths: Vec<String>,
}

#[derive(Debug)]
pub struct Limits {
    pub memory_mib: u64,
    pub call_ms: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            memory_mib: 64,
            call_ms: 50,
        }
    }
}

#[derive(Debug)]
pub struct Data {
    pub files: Vec<String>,
}

#[derive(Debug)]
pub struct Provides {
    pub theme: Option<String>,
    pub icons: Option<String>,
    pub planet: Option<String>,
    pub continents: Option<String>,
}

#[derive(Debug)]
pub struct Surface {
    pub title: String,
    pub min_width: u64,
    pub min_height: u64,
}

#[derive(Debug)]
pub struct Paid {
    pub license: String,
    pub price: String,
}

#[derive(Debug)]
pub struct Problem {
    pub file: PathBuf,
    pub line: usize,
    pub message: String,
    pub suggestion: String,
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}:{}: error: {}\n  {}",
            self.file.display(),
            self.line,
            self.message,
            self.suggestion
        )
    }
}

impl Manifest {
    pub fn origin(&self) -> &str {
        &self.origin
    }

    pub(crate) fn state_key(&self) -> Cow<'_, str> {
        if self.origin == LEGACY_ORIGIN {
            // Legacy installs own their old state in place.
            Cow::Borrowed(&self.id)
        } else {
            Cow::Owned(format!("{}.{}", self.id, self.origin))
        }
    }

    /// Read a local manifest, limiting the read before TOML parsing.
    pub fn read(path: &Path) -> Result<Self, Vec<Problem>> {
        Self::parse_bytes(path, &read_bytes(path)?)
    }

    /// Read a manifest from an earlier Roomia install or staged package, only to remove,
    /// replace or finish adopting it. Drops, rather than refuses, plugin secrets and accepts
    /// the old `wasm32-wasip2` target. Never use this to install, run or export a plugin.
    pub(crate) fn read_previous(path: &Path) -> Result<Self, Vec<Problem>> {
        let bytes = read_bytes(path)?;
        let text = utf8(path, &bytes)?;
        Self::parse_for(path, text, false, true)
    }

    /// Parse a local manifest from bytes, including its UTF-8 check.
    pub fn parse_bytes(path: &Path, bytes: &[u8]) -> Result<Self, Vec<Problem>> {
        Self::parse(path, utf8(path, bytes)?)
    }

    /// Parse a local manifest.
    pub fn parse(path: &Path, text: &str) -> Result<Self, Vec<Problem>> {
        Self::parse_for(path, text, false, false)
    }

    /// Parse a marketplace manifest, where source and build are required.
    pub fn parse_marketplace(path: &Path, text: &str) -> Result<Self, Vec<Problem>> {
        Self::parse_for(path, text, true, false)
    }

    fn parse_for(
        path: &Path,
        text: &str,
        marketplace: bool,
        previous: bool,
    ) -> Result<Self, Vec<Problem>> {
        if text.len() > MAX_BYTES {
            return Err(vec![size_problem(path)]);
        }
        let document = Document::parse(text).map_err(|error| {
            let mut problem = file_problem(
                path,
                error.message(),
                "Fix the TOML syntax at this location.",
            );
            problem.line = error.span().map_or(1, |span| line_of(text, span.start));
            vec![problem]
        })?;
        let mut problems = Vec::new();
        let mut root = Fields::new(document.as_table(), "", 0, &mut problems);
        root.previous = previous;
        let mut manifest = Self::from_fields(&mut root, marketplace);
        root.check_unknown();
        if !problems.is_empty() {
            problems.sort_by_key(|issue| issue.at);
            // Count on from the problem before: a file can have thousands of them.
            let (mut line, mut seen) = (1, 0);
            return Err(problems
                .into_iter()
                .map(|issue| {
                    let at = issue.at.min(text.len());
                    line += text.as_bytes()[seen..at]
                        .iter()
                        .filter(|b| **b == b'\n')
                        .count();
                    seen = at;
                    Problem {
                        file: path.to_owned(),
                        line,
                        message: issue.message,
                        suggestion: issue.suggestion,
                    }
                })
                .collect());
        }
        manifest.settings = document
            .into_mut()
            .as_table()
            .get("settings")
            .and_then(|item| item.clone().into_table().ok());
        Ok(manifest)
    }

    fn from_fields(root: &mut Fields<'_, '_>, marketplace: bool) -> Self {
        let kind = root.string("kind", true, |value| {
            one_of(value, &["plugin", "connector"])
        });
        let permissions = root
            .table("permissions", false, Permissions::parse)
            .unwrap_or_default();
        let provides = root.table(
            "provides",
            has(&permissions.common, "data"),
            Provides::parse,
        );
        let data_only = kind.as_deref() == Some("plugin")
            && provides.is_some()
            && permissions.common.iter().all(|name| name == "data")
            && permissions.dangerous.is_empty()
            && !root.table.contains_key("settings");
        let module = root.string("module", !data_only, wasm_path);
        let module_sha256 = root.string("module_sha256", module.is_some(), |value| {
            rule(is_hex(value, 64), "Use a 64-digit hexadecimal SHA-256.")
        });
        if data_only && module.is_none() && module_sha256.is_some() {
            root.issue(
                "module_sha256",
                "requires a module",
                "Remove module_sha256 or specify a module.",
            );
        }
        // `[secrets]` configured the removed permission: name that, not an unknown field.
        root.known.push(REMOVED_SECRETS);
        if !root.previous && root.table.contains_key(REMOVED_SECRETS) {
            root.issue(
                REMOVED_SECRETS,
                "is refused: plugin secrets were removed from Roomia",
                SECRETS_REMEDY,
            );
        }
        let surface = root.scoped("surface", has(&permissions.common, "surface"), |fields| {
            Surface {
                title: fields.string("title", true, nonempty).unwrap_or_default(),
                min_width: fields
                    .number("min_width", true, 1, i64::MAX as u64)
                    .unwrap_or_default(),
                min_height: fields
                    .number("min_height", true, 1, i64::MAX as u64)
                    .unwrap_or_default(),
            }
        });
        root.table("settings", false, |fields| {
            // Settings keys and defaults are defined by the plugin.
            fields.check_keys = false;
            for (key, item) in fields.table.iter() {
                if crate::settings::value(item).is_none() {
                    fields.issue(
                        key,
                        "has an unsupported default type",
                        "Use a string, integer, float, boolean or list of strings.",
                    );
                }
            }
        });
        let previous = root.previous;
        Self {
            schema: root.number("schema", true, 1, 1).unwrap_or_default(),
            id: root.string("id", true, valid_id).unwrap_or_default(),
            origin: LEGACY_ORIGIN.into(),
            name: root
                .string("name", true, |value| short(value, previous))
                .unwrap_or_default(),
            version: root
                .string("version", true, |value| {
                    semver(value)?;
                    short(value, previous)
                })
                .unwrap_or_default(),
            kind: kind.unwrap_or_default(),
            description: root
                .string("description", true, |value| {
                    nonempty(value)?;
                    rule(value.chars().count() <= 160, "Use at most 160 characters.")
                })
                .unwrap_or_default(),
            authors: {
                let authors = root.list("authors", false, false, |value| short(value, previous));
                if !previous && authors.len() > MAX_AUTHORS {
                    root.issue("authors", "is too long", "List at most 16 authors.");
                }
                authors
            },
            code_license: root
                .string("code_license", true, |value| {
                    rule(
                        spdx::valid(value),
                        "Use an SPDX license expression, such as MIT OR Apache-2.0.",
                    )
                })
                .unwrap_or_default(),
            homepage: root.string("homepage", false, |value| {
                rule(parse_url(value).is_some(), "Use an absolute URL.")
            }),
            source: root.string("source", marketplace, |value| {
                rule(
                    valid_source(value),
                    "Use an HTTPS Git repository URL without credentials, a query or a fragment.",
                )
            }),
            api: root
                .string("api", true, |value| {
                    rule(
                        api_version(value),
                        "Use an API version such as 0.1 or 0.1.0.",
                    )
                })
                .unwrap_or_default(),
            min_roomia: root.string("min_roomia", false, semver),
            platforms: root.list("platforms", true, true, |value| one_of(value, PLATFORMS)),
            lease_days: root
                .number("lease_days", false, 1, DEFAULT_LEASE_DAYS)
                .unwrap_or(DEFAULT_LEASE_DAYS),
            module,
            module_sha256,
            build: root.table("build", marketplace, Build::parse),
            permissions,
            limits: root
                .table("limits", false, Limits::parse)
                .unwrap_or_default(),
            settings: None,
            data: root.table("data", false, |fields| Data {
                files: fields.list("files", true, false, relative_path),
            }),
            provides,
            surface,
            paid: root.table("paid", false, Paid::parse),
        }
    }
}

impl Build {
    fn parse(fields: &mut Fields<'_, '_>) -> Self {
        let previous = fields.previous;
        Self {
            rev: fields
                .string("rev", true, |value| {
                    rule(
                        is_hex(value, 40) || is_hex(value, 64),
                        "Use the full hexadecimal Git commit ID.",
                    )
                })
                .unwrap_or_default(),
            toolchain: fields
                .string("toolchain", true, |value| {
                    rule(
                        pinned_toolchain(value),
                        "Pin the toolchain version, for example 1.93.0 or tinygo 0.37.0.",
                    )
                })
                .unwrap_or_default(),
            target: fields
                .string("target", true, |value| {
                    rule(
                        value == TARGET || (previous && value == WASI_TARGET),
                        "Use wasm32-unknown-unknown. Roomia has no WASI: the runtime refuses \
                         every wasi import.",
                    )
                })
                .unwrap_or_default(),
            command: fields.string("command", true, nonempty).unwrap_or_default(),
            output: fields.string("output", true, wasm_path).unwrap_or_default(),
        }
    }
}

impl Permissions {
    fn parse(fields: &mut Fields<'_, '_>) -> Self {
        let common = fields.list("common", false, false, |name| {
            permission(name, COMMON, DANGEROUS)
        });
        let dangerous = fields.list("dangerous", false, false, |name| {
            permission(name, DANGEROUS, COMMON)
        });
        let previous = fields.previous;
        Self {
            net: fields.scoped("net", has(&dangerous, "net"), |scope| Net {
                hosts: scope.list("hosts", true, true, |host| {
                    rule(
                        parse_host_entry(host).is_some(),
                        "Use a hostname with an optional :port, without a URL, IP address or wildcard.",
                    )?;
                    // Two scripts can have letters that look the same.
                    rule(
                        previous || host.is_ascii(),
                        "Use the ASCII form of the hostname, which starts with xn--.",
                    )
                }),
                requests_per_minute: scope
                    .number("requests_per_minute", true, 1, i64::MAX as u64)
                    .unwrap_or_default(),
                megabytes_per_day: scope
                    .number("megabytes_per_day", true, 1, i64::MAX as u64)
                    .unwrap_or_default(),
            }),
            notes: fields.scoped("notes", has(&dangerous, "notes"), |scope| Notes {
                folders: scope.list("folders", true, true, relative_path),
            }),
            jobs: fields.scoped("jobs", has(&dangerous, "jobs"), |scope| Jobs {
                agents: scope.list("agents", true, true, nonempty),
                max_per_day: scope
                    .number("max_per_day", true, 1, i64::MAX as u64)
                    .unwrap_or_default(),
            }),
            files: fields.scoped("files", has(&dangerous, "files"), |scope| Files {
                paths: scope.list("paths", true, true, relative_path),
            }),
            common,
            dangerous,
        }
    }
}

impl Limits {
    fn parse(fields: &mut Fields<'_, '_>) -> Self {
        let defaults = Self::default();
        Self {
            memory_mib: fields
                .number("memory_mib", false, 1, 256)
                .unwrap_or(defaults.memory_mib),
            call_ms: fields
                .number("call_ms", false, 1, 1000)
                .unwrap_or(defaults.call_ms),
        }
    }
}

impl Provides {
    fn parse(fields: &mut Fields<'_, '_>) -> Self {
        let provides = Self {
            theme: fields.string("theme", false, relative_path),
            icons: fields.string("icons", false, relative_path),
            planet: fields.string("planet", false, relative_path),
            continents: fields.string("continents", false, relative_path),
        };
        if fields.table.is_empty() {
            fields.issue_at(
                fields.at,
                "[provides] is empty",
                "List a theme, icons, a planet or continents.",
            );
        }
        provides
    }
}

impl Paid {
    fn parse(fields: &mut Fields<'_, '_>) -> Self {
        Self {
            license: fields
                .string("license", true, |value| {
                    rule(
                        value
                            .strip_prefix("ed25519:")
                            .and_then(|key| STANDARD.decode(key).ok())
                            .is_some_and(|key| key.len() == 32),
                        "Use ed25519: followed by the Base64-encoded 32-byte public key.",
                    )
                })
                .unwrap_or_default(),
            price: fields.string("price", true, nonempty).unwrap_or_default(),
        }
    }
}

/// Read at most one byte over the limit, so that the parser can refuse a longer file.
fn read_bytes(path: &Path) -> Result<Vec<u8>, Vec<Problem>> {
    let mut bytes = Vec::new();
    fs::metadata(path)
        .and_then(|metadata| {
            if metadata.is_file() {
                File::open(path)
            } else {
                Err(io::Error::other("expected a regular file"))
            }
        })
        .and_then(|file| file.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes))
        .map_err(|error| {
            vec![file_problem(
                path,
                format!("could not read the manifest: {error}"),
                "Put a readable manifest.toml in the plugin directory.",
            )]
        })?;
    Ok(bytes)
}

fn utf8<'a>(path: &Path, bytes: &'a [u8]) -> Result<&'a str, Vec<Problem>> {
    if bytes.len() > MAX_BYTES {
        return Err(vec![size_problem(path)]);
    }
    std::str::from_utf8(bytes).map_err(|error| {
        let mut problem = file_problem(
            path,
            "the manifest is not valid UTF-8",
            "Save manifest.toml as UTF-8.",
        );
        problem.line = 1 + bytes[..error.valid_up_to()]
            .iter()
            .filter(|&&byte| byte == b'\n')
            .count();
        vec![problem]
    })
}

fn file_problem(path: &Path, message: impl Into<String>, suggestion: &str) -> Problem {
    Problem {
        file: path.to_owned(),
        line: 1,
        message: message.into(),
        suggestion: suggestion.to_owned(),
    }
}

fn size_problem(path: &Path) -> Problem {
    file_problem(
        path,
        "the manifest exceeds 64 KiB",
        "Reduce manifest.toml to at most 65,536 bytes.",
    )
}

type Rule = Result<(), String>;

fn rule(valid: bool, suggestion: &str) -> Rule {
    if valid {
        Ok(())
    } else {
        Err(suggestion.to_owned())
    }
}

fn nonempty(value: &str) -> Rule {
    rule(!value.trim().is_empty(), "Use a non-empty string.")
}

/// A name shown to the user when they decide. A longer one could push the question out of sight.
fn short(value: &str, previous: bool) -> Rule {
    nonempty(value)?;
    rule(
        previous || value.chars().count() <= MAX_NAME_CHARS,
        "Use at most 64 characters.",
    )
}

/// Whether `c` is a control, line separator or text direction character. Text with one can hide or
/// reorder what is shown around it.
pub fn redraws(c: char) -> bool {
    matches!(
        c,
        '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}'
    ) || c.is_control()
}

fn one_of(value: &str, allowed: &[&str]) -> Rule {
    if allowed.contains(&value) {
        return Ok(());
    }
    Err(format!("Use one of {}.", allowed.join(", ")))
}

fn has(values: &[String], name: &str) -> bool {
    values.iter().any(|value| value == name)
}

fn permission(name: &str, allowed: &[&str], other: &[&str]) -> Rule {
    if NEVER.contains(&name) {
        return Err(format!("Remove {name:?}; it is a never permission."));
    }
    if other.contains(&name) {
        let list = if allowed == COMMON {
            "dangerous"
        } else {
            "common"
        };
        return Err(format!("Move {name:?} to permissions.{list}."));
    }
    one_of(name, allowed)
}

fn semver(value: &str) -> Rule {
    rule(
        Version::parse(value).is_ok(),
        "Use SemVer, for example 1.2.3.",
    )
}

fn api_version(value: &str) -> bool {
    Version::parse(value).is_ok()
        || (value.matches('.').count() == 1 && Version::parse(&format!("{value}.0")).is_ok())
}

fn pinned_toolchain(value: &str) -> bool {
    if Version::parse(value).is_ok() {
        return true;
    }
    if let Some((channel, date)) = value.split_once('-')
        && matches!(channel, "stable" | "beta" | "nightly")
    {
        return date.len() == 10 && chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d").is_ok();
    }
    value
        .rsplit_once(' ')
        .is_some_and(|(tool, version)| !tool.trim().is_empty() && api_version(version))
}

pub(crate) fn parse_host_entry(entry: &str) -> Option<(String, u16)> {
    if entry.contains(['/', '\\', '?', '#', '@', '*', '%'])
        || entry.chars().any(char::is_whitespace)
    {
        return None;
    }
    let (host, port) = match entry.split_once(':') {
        Some((host, port)) => {
            if port.is_empty() || port.starts_with('0') || !port.bytes().all(|b| b.is_ascii_digit())
            {
                return None;
            }
            (host, port.parse::<u16>().ok()?)
        }
        None => (entry, 443),
    };
    match Host::parse(host) {
        Ok(Host::Domain(domain)) => Some((domain, port)),
        _ => None,
    }
}

pub(crate) fn valid_id(id: &str) -> Rule {
    rule(
        id != "anchors",
        "Choose an ID other than the reserved name anchors.",
    )?;
    rule(
        !matches!(id, "grants" | "enabled"),
        "Choose an ID other than the reserved names grants and enabled.",
    )?;
    rule(
        id.len() <= 40
            && id.starts_with(|c: char| c.is_ascii_lowercase())
            && id
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
        "Start with a lowercase ASCII letter and use at most 40 lowercase letters, digits or hyphens.",
    )
}

pub(crate) fn valid_origin(origin: &str) -> bool {
    origin == LEGACY_ORIGIN
        || origin.split_once('-').is_some_and(|(source, digest)| {
            matches!(source, "url" | "folder" | "archive")
                && digest.len() == 64
                && digest
                    .bytes()
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        })
}

pub(crate) fn origin_parts(origin: &str) -> Option<(&str, Option<&str>)> {
    if origin == LEGACY_ORIGIN {
        return Some((LEGACY_ORIGIN, None));
    }
    valid_origin(origin)
        .then(|| {
            origin
                .split_once('-')
                .map(|(kind, digest)| (kind, Some(digest)))
        })
        .flatten()
}

pub(crate) fn is_local_origin(origin: &str) -> bool {
    valid_origin(origin)
        && origin
            .split_once('-')
            .is_some_and(|(kind, _)| matches!(kind, "folder" | "archive"))
}

pub(crate) fn authors_compatible(installed: &[String], incoming: &[String]) -> bool {
    let old: HashSet<&str> = installed
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|author| !author.is_empty())
        .collect();
    let new: HashSet<&str> = incoming
        .iter()
        .map(String::as_str)
        .map(str::trim)
        .filter(|author| !author.is_empty())
        .collect();
    match (old.is_empty(), new.is_empty()) {
        (true, true) => true,
        (true, false) | (false, true) => false,
        (false, false) => !old.is_disjoint(&new),
    }
}

pub(crate) fn is_hex(value: &str, length: usize) -> bool {
    value.len() == length && value.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn valid_source(value: &str) -> bool {
    value.starts_with("https://")
        && !value.chars().any(redraws)
        && parse_url(value).is_some_and(|url| {
            url.host().is_some()
                && !url.path().trim_matches('/').is_empty()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        })
}

fn parse_url(value: &str) -> Option<Url> {
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) || value.contains('\\') {
        return None;
    }
    Url::parse(value).ok()
}

fn relative_path(value: &str) -> Rule {
    rule(
        !value.trim().is_empty()
            && !value.starts_with('/')
            && !value.contains(['\\', ':'])
            && !value.chars().any(char::is_control)
            && value
                .split('/')
                .all(|part| part.trim_end_matches(' ') != ".."),
        "Use a relative path with / and no parent traversal.",
    )
}

fn wasm_path(value: &str) -> Rule {
    relative_path(value)?;
    rule(value.ends_with(".wasm"), "Use a path ending in .wasm.")
}

struct Issue {
    at: usize,
    message: String,
    suggestion: String,
}

/// A table reader that remembers which fields it handled, including optional fields.
struct Fields<'a, 'p> {
    table: &'a dyn TableLike,
    prefix: String,
    at: usize,
    known: Vec<&'static str>,
    check_keys: bool,
    /// Reading an earlier install: what Roomia no longer supports is let through, not refused.
    previous: bool,
    problems: &'p mut Vec<Issue>,
}

impl<'a, 'p> Fields<'a, 'p> {
    fn new(
        table: &'a dyn TableLike,
        prefix: &str,
        at: usize,
        problems: &'p mut Vec<Issue>,
    ) -> Self {
        Self {
            table,
            prefix: prefix.to_owned(),
            at,
            known: Vec::new(),
            check_keys: true,
            previous: false,
            problems,
        }
    }

    /// The key as shown in a problem. The author chooses the unknown and setting names, so
    /// control characters are escaped before they can reach a terminal.
    fn path(&self, key: &str) -> String {
        let key = key.escape_debug();
        if self.prefix.is_empty() {
            key.to_string()
        } else {
            format!("{}.{key}", self.prefix)
        }
    }

    fn offset(&self, key: &str) -> usize {
        self.table
            .get_key_value(key)
            .and_then(|(name, item)| name.span().or_else(|| item.span()))
            .map_or(self.at, |span| span.start)
    }

    fn issue_at(&mut self, at: usize, message: impl Into<String>, suggestion: impl Into<String>) {
        self.problems.push(Issue {
            at,
            message: message.into(),
            suggestion: suggestion.into(),
        });
    }

    fn issue(&mut self, key: &str, message: &str, suggestion: impl Into<String>) {
        self.issue_at(
            self.offset(key),
            format!("{} {message}", self.path(key)),
            suggestion,
        );
    }

    fn field(&mut self, key: &'static str, required: bool) -> Option<&'a Item> {
        self.known.push(key);
        let item = self.table.get(key);
        if item.is_none() && required {
            self.issue(key, "is required", format!("Add {}.", self.path(key)));
        }
        item
    }

    fn string(
        &mut self,
        key: &'static str,
        required: bool,
        check: impl Fn(&str) -> Rule,
    ) -> Option<String> {
        let item = self.field(key, required)?;
        let Some(value) = item.as_str() else {
            self.issue(key, "must be a string", "Enclose the value in quotes.");
            return None;
        };
        if value.contains(['\r', '\n']) {
            self.issue(key, "must be one line", "Remove the line breaks.");
        } else if !self.previous && value.chars().any(redraws) {
            self.issue(key, &format!("has an invalid value {value:?}"), PLAIN);
        } else if let Err(suggestion) = check(value) {
            self.issue(key, &format!("has an invalid value {value:?}"), suggestion);
        }
        Some(value.to_owned())
    }

    fn number(&mut self, key: &'static str, required: bool, min: u64, max: u64) -> Option<u64> {
        let item = self.field(key, required)?;
        let value = item
            .as_integer()
            .and_then(|number| u64::try_from(number).ok());
        if !value.is_some_and(|number| (min..=max).contains(&number)) {
            let message = match (min, max) {
                (1, 1) => "must be the integer 1".to_owned(),
                (1, max) if max == i64::MAX as u64 => "must be a positive integer".to_owned(),
                _ => format!("must be an integer from {min} to {max}"),
            };
            self.issue(
                key,
                &message,
                format!("Set {} to a supported integer.", self.path(key)),
            );
        }
        value
    }

    fn list(
        &mut self,
        key: &'static str,
        required: bool,
        nonempty: bool,
        check: impl Fn(&str) -> Rule,
    ) -> Vec<String> {
        let Some(item) = self.field(key, required) else {
            return Vec::new();
        };
        let Some(array) = item.as_array() else {
            self.issue(
                key,
                "must be a list of strings",
                "Use an array of quoted strings.",
            );
            return Vec::new();
        };
        if nonempty && array.is_empty() {
            self.issue(key, "must list at least one entry", "Add an entry.");
        }
        let mut seen = HashSet::new();
        let path = self.path(key);
        let mut values = Vec::new();
        for item in array {
            let at = item.span().map_or(self.offset(key), |span| span.start);
            let Some(value) = item.as_str() else {
                self.issue_at(
                    at,
                    format!("{path} entries must be strings"),
                    "Enclose the entry in quotes.",
                );
                continue;
            };
            if value == REMOVED_SECRETS
                && matches!(
                    path.as_str(),
                    "permissions.common" | "permissions.dangerous"
                )
            {
                if !self.previous {
                    self.issue_at(
                        at,
                        format!("{path} asks for secrets: plugin secrets were removed from Roomia"),
                        SECRETS_REMEDY,
                    );
                }
                continue;
            }
            if value.chars().any(char::is_control) || !self.previous && value.chars().any(redraws) {
                self.issue_at(at, format!("{path} has an invalid entry {value:?}"), PLAIN);
            } else if let Err(suggestion) = check(value) {
                let reason = if NEVER.contains(&value)
                    && matches!(
                        path.as_str(),
                        "permissions.common" | "permissions.dangerous"
                    ) {
                    "requests never permission"
                } else {
                    "has an invalid entry"
                };
                self.issue_at(at, format!("{path} {reason} {value:?}"), suggestion);
            } else if !seen.insert(value) {
                self.issue_at(
                    at,
                    format!("{path} lists {value:?} twice"),
                    "Remove the duplicate entry.",
                );
            }
            values.push(value.to_owned());
        }
        values
    }

    fn table<T>(
        &mut self,
        key: &'static str,
        required: bool,
        read: impl FnOnce(&mut Fields<'_, '_>) -> T,
    ) -> Option<T> {
        let item = self.field(key, required)?;
        let Some(table) = item.as_table_like() else {
            self.issue(key, "must be a table", format!("Use [{}].", self.path(key)));
            return None;
        };
        let mut nested = Fields::new(table, &self.path(key), self.offset(key), self.problems);
        nested.previous = self.previous;
        let value = read(&mut nested);
        nested.check_unknown();
        Some(value)
    }

    fn scoped<T>(
        &mut self,
        key: &'static str,
        enabled: bool,
        read: impl FnOnce(&mut Fields<'_, '_>) -> T,
    ) -> Option<T> {
        if !enabled && self.table.contains_key(key) {
            self.issue(
                key,
                "has a scope without the corresponding permission",
                format!("Remove the scope or request the {key:?} permission."),
            );
        }
        self.table(key, enabled, read)
    }

    fn check_unknown(&mut self) {
        if self.check_keys {
            for (key, _) in self.table.iter() {
                if self.known.contains(&key) {
                    continue;
                }
                let suggestion = nearest_key(key, &self.known).map_or_else(
                    || "Remove the field.".to_owned(),
                    |near| format!("Did you mean `{near}`?"),
                );
                self.issue_at(
                    self.offset(key),
                    format!("unknown field `{}`", self.path(key)),
                    suggestion,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_problem_carries_its_own_line() {
        let text = "id = 1\n\nzz = 1\nyy = 1 # é\n[build]\nxx = 1\n";
        let problems = Manifest::parse(Path::new("m"), text).unwrap_err();
        let lines = |key: &str| {
            let unknown = format!("unknown field `{key}`");
            let found: Vec<_> = problems.iter().filter(|p| p.message == unknown).collect();
            found.iter().map(|p| p.line).collect::<Vec<_>>()
        };
        assert_eq!(
            (lines("zz"), lines("yy"), lines("build.xx")),
            (vec![3], vec![4], vec![6])
        );
        assert!(problems.is_sorted_by_key(|problem| problem.line));
    }

    #[test]
    fn a_header_after_many_mistakes_is_an_error_and_not_a_panic() {
        // toml_edit 0.25.21 panicked on this one.
        let text = ["={n\ni,", &".".repeat(79), ",\u{2}}\n["].concat();
        assert!(
            !Manifest::parse(Path::new("m"), &text)
                .unwrap_err()
                .is_empty()
        );
    }

    fn manifest_with_hosts(hosts: &[&str]) -> Result<Manifest, Vec<Problem>> {
        let entries = hosts
            .iter()
            .map(|host| format!("{host:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        let text = format!(
            r#"
schema = 1
id = "net-test"
name = "Net Test"
version = "0.1.0"
kind = "connector"
description = "Test manifest for net host rules."
code_license = "MIT"
api = "0.1"
platforms = ["linux"]
module = "plugin.wasm"
module_sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"

[permissions]
dangerous = ["net"]

[permissions.net]
hosts = [{entries}]
requests_per_minute = 10
megabytes_per_day = 5
"#
        );
        Manifest::parse(Path::new(FILE_NAME), &text)
    }

    #[test]
    fn a_wasi_build_target_is_read_only_from_an_earlier_install() {
        let text = format!(
            r#"
schema = 1
id = "wasi-test"
name = "WASI Test"
version = "0.1.0"
kind = "plugin"
description = "Test manifest for the build target."
code_license = "MIT"
api = "0.1"
platforms = ["linux"]
module = "plugin.wasm"
module_sha256 = "{}"

[build]
rev = "{}"
toolchain = "1.93.0"
target = "wasm32-wasip2"
command = "cargo build"
output = "plugin.wasm"
"#,
            "a".repeat(64),
            "b".repeat(40)
        );
        let path = Path::new(FILE_NAME);
        let problems = Manifest::parse(path, &text).unwrap_err();
        assert_eq!(problems.len(), 1);
        assert!(problems[0].message.contains("build.target"));
        assert!(problems[0].suggestion.contains("no WASI"));
        let previous = Manifest::parse_for(path, &text, false, true).unwrap();
        assert_eq!(previous.build.unwrap().target, WASI_TARGET);
    }

    #[test]
    fn net_hosts_accept_domains_with_optional_ports() {
        let manifest = manifest_with_hosts(&[
            "api.example.com",
            "api.example.com:443",
            "api.example.com:8443",
            "API.Example.COM:1",
            "max-port.example.com:65535",
        ])
        .unwrap();
        assert_eq!(manifest.permissions.net.unwrap().hosts.len(), 5);
    }

    #[test]
    fn net_hosts_reject_invalid_ports_ip_literals_urls_wildcards_and_whitespace() {
        for invalid in [
            "api.example.com:0",
            "api.example.com:0443",
            "api.example.com:65536",
            "api.example.com:abc",
            "api.example.com:",
            ":8443",
            "api.example.com:8443:9443",
            "127.0.0.1",
            "127.0.0.1:8443",
            "[::1]",
            "[::1]:8443",
            "https://api.example.com",
            "*.example.com",
            "api.example.com ",
        ] {
            let problems = manifest_with_hosts(&[invalid]).unwrap_err();
            assert_eq!(problems.len(), 1, "{invalid}");
            assert!(
                problems[0].message.contains("permissions.net.hosts"),
                "{invalid}: {}",
                problems[0].message
            );
        }
    }
}
