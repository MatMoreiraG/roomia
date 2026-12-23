//! The user's git config without the secrets in it (#292): tokens in `url.*.insteadOf`,
//! `http.extraHeader`, proxy passwords, inline credential helpers, `sendemail.smtpPass` and the
//! like. The files are read here, outside the sandbox, by a parser of our own, so nothing in them
//! runs. Nothing here prints a value, nor a subsection, which can hold a token as well.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    ffi::OsStr,
    fs, io,
    path::{Path, PathBuf},
    sync::LazyLock,
};

use regex::{Regex, RegexSet};

/// A git config is a few kilobytes; a larger file is withheld whole rather than read.
const MAX_SIZE: u64 = 1024 * 1024;

/// Which files a sandbox covers. Each platform uses two of these.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub(super) enum Cover {
    /// Git ignores these files in this sandbox, or has no network there.
    Always,
    /// Git needs them: leave a file whose secret it uses to reach a remote.
    UnlessNetwork,
    /// Git needs them and the platform can't put a cleaned copy in place.
    Never,
}

/// A config file that holds secrets.
#[derive(Debug)]
pub(super) struct Found {
    /// Its real path, links followed.
    pub path: PathBuf,
    /// Its content without the secrets.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub text: Vec<u8>,
    /// The keys left out, subsections as `*`.
    keys: BTreeSet<String>,
    /// Whether one of them is a key git uses to reach a remote.
    network: bool,
}

/// The files to cover among those the sandbox shows (`shown`), but none in the folder `kept` (see
/// [`writable`]). One left as it is gets a notice.
pub(super) fn to_cover(
    home: &Path,
    kept: Option<&Path>,
    cover: Cover,
    shown: impl Fn(&Path) -> bool,
) -> Vec<Found> {
    choose(find(home, roots(home)), kept, cover, shown)
}

/// The files to cover beside the gate, and the gate.
#[cfg(target_os = "linux")]
pub(super) struct Gated {
    pub files: Vec<Found>,
    /// The gate runs until every copy of this pipe end is closed.
    pub alive: Option<io::PipeWriter>,
    /// Whether it serves URLs. Only git itself can use those: libgit2, which cargo has built in,
    /// doesn't send the gate's login.
    pub urls: bool,
}

/// As [`to_cover`] with [`Cover::UnlessNetwork`], but a file whose secrets the gate can add to
/// git's requests from outside the sandbox is covered too. Without `urls` the gate adds only
/// proxy logins. For the gate a file in `kept` counts as the repository's own config.
#[cfg(target_os = "linux")]
pub(super) fn to_gate(
    home: &Path,
    workspace: &Path,
    kept: Option<&Path>,
    push: bool,
    urls: bool,
    shown: impl Fn(&Path) -> bool,
) -> Gated {
    // The gate must not add a secret from a file this sandbox hides, nor name a user from one.
    let read_shown = |roots: Vec<PathBuf>| {
        let mut files = read(home, roots);
        files.retain(|path, _| shown(path));
        files
    };
    let files = read_shown(roots(home));
    let with = |plans: &[Replaced]| {
        let found = files
            .iter()
            .enumerate()
            .filter_map(|(index, (path, config))| {
                let none = Replaced::new();
                found(path, config.as_ref(), plans.get(index).unwrap_or(&none))
            });
        choose(found.collect(), kept, Cover::UnlessNetwork, |_| true)
    };
    let stays = |path: &Path| kept.is_some_and(|dir| path.starts_with(dir));
    let gated = || -> io::Result<Option<(Vec<Replaced>, bool, io::PipeWriter)>> {
        let needed = |entry: &Entry| entry.is_secret() && entry.is_network();
        // One for each file, so a plan is found by its file's index.
        let entries: Vec<&[Entry]> = files
            .iter()
            .map(|(path, config)| {
                let config = config.as_ref().filter(|_| !stays(path));
                let entries = config.map(|config| config.entries.as_slice());
                entries.unwrap_or_default()
            })
            .collect();
        if !entries.iter().copied().flatten().any(needed) {
            return Ok(None);
        }
        let mut repo: Vec<Entry> = read_shown(repo_roots(workspace))
            .into_values()
            .flatten()
            .flat_map(|config: Config| config.entries)
            .collect();
        for (path, config) in &files {
            if let Some(config) = config
                && stays(path)
            {
                repo.extend_from_slice(&config.entries);
            }
        }
        let mut gate = super::git_gate::Gate::open(push, urls)?;
        let plans = gate.plan(&entries, &repo);
        if gate.is_empty() {
            return Ok(None);
        }
        let has_routes = gate.has_routes();
        Ok(Some((plans, has_routes, gate.start()?)))
    };
    let (plans, urls, alive) = match gated() {
        Ok(Some((plans, urls, alive))) => (plans, urls, Some(alive)),
        Ok(None) => (Vec::new(), false, None),
        Err(error) => {
            eprintln!("roomia: the git gate did not start: {error}");
            (Vec::new(), false, None)
        }
    };
    Gated {
        files: with(&plans),
        alive,
        urls,
    }
}

/// The config files of the repository `workspace` is in, a linked worktree's included.
#[cfg(target_os = "linux")]
fn repo_roots(workspace: &Path) -> Vec<PathBuf> {
    // An agent can write these, and reading a pipe could hang.
    let read_small = |path: &Path| -> Option<Vec<u8>> {
        let meta = fs::metadata(path).ok()?;
        (meta.is_file() && meta.len() <= MAX_SIZE).then(|| fs::read(path).ok())?
    };
    for dir in workspace.ancestors() {
        let mut git = dir.join(".git");
        if !git.is_dir() {
            let Some(link) = read_small(&git) else {
                continue;
            };
            let Some(target) = link.strip_prefix(b"gitdir: ") else {
                continue;
            };
            git = dir.join(roomia_platform::fs::path_from_bytes(
                target.trim_ascii_end(),
            ));
        }
        let common = match read_small(&git.join("commondir")) {
            Some(path) => git.join(roomia_platform::fs::path_from_bytes(path.trim_ascii_end())),
            None => git.clone(),
        };
        return vec![common.join("config"), git.join("config.worktree")];
    }
    Vec::new()
}

fn choose(
    files: Vec<Found>,
    kept: Option<&Path>,
    cover: Cover,
    shown: impl Fn(&Path) -> bool,
) -> Vec<Found> {
    files
        .into_iter()
        .filter(|file| shown(&file.path))
        .filter(|file| {
            let why = match cover {
                _ if kept.is_some_and(|dir| file.path.starts_with(dir)) => {
                    "it is in the workspace, where a cleaned copy could be committed"
                }
                Cover::Always => return true,
                Cover::UnlessNetwork if !file.network => return true,
                Cover::UnlessNetwork => "git needs it to reach a remote",
                Cover::Never => "this platform's sandbox can't show a cleaned copy",
            };
            let keys: Vec<_> = file.keys.iter().map(String::as_str).collect();
            eprintln!(
                "roomia: the agent can read the secrets in {} ({}): {why}",
                file.path.display(),
                keys.join(", ")
            );
            false
        })
        .collect()
}

/// How a sandbox shows a path of the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Shown {
    Hidden,
    ReadOnly,
    Writable,
}

/// Whether the sandbox options `args` leave the host's own file visible at the real `path`.
pub(super) fn shows<'a>(args: impl IntoIterator<Item = &'a OsStr>, path: &Path) -> bool {
    last_mount(args, path) != Shown::Hidden
}

/// The real path of `workspace` when the sandbox options `args` let the agent write there. A
/// config file inside it, such as one of a dotfiles repository, must stay as it is: a cleaned
/// copy would show as a change to the file, and could be committed.
pub(super) fn writable<'a>(
    args: impl IntoIterator<Item = &'a OsStr>,
    workspace: &Path,
) -> Option<PathBuf> {
    let real = roomia_platform::fs::canonicalize(workspace).ok()?;
    (last_mount(args, &real) == Shown::Writable).then_some(real)
}

/// What the options `args` make of the real `path`: the last mount that covers it decides.
fn last_mount<'a>(args: impl IntoIterator<Item = &'a OsStr>, path: &Path) -> Shown {
    let mut shown = Shown::Hidden;
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let (host, target) = match arg.to_str() {
            Some(flag @ ("--bind" | "--dev-bind" | "--ro-bind")) => {
                let source = args.next();
                let target = args.next();
                let host = match flag {
                    _ if source != target => Shown::Hidden,
                    "--ro-bind" => Shown::ReadOnly,
                    _ => Shown::Writable,
                };
                (host, target)
            }
            Some("--tmpfs" | "--dev" | "--proc") => (Shown::Hidden, args.next()),
            Some("--perms" | "--size" | "--chdir" | "--dir" | "--remount-ro" | "--profile") => {
                args.next();
                continue;
            }
            Some("--setenv" | "--symlink") => {
                args.nth(1);
                continue;
            }
            _ => continue,
        };
        let Some(target) = target.map(Path::new) else {
            break;
        };
        let real = roomia_platform::fs::canonicalize(target);
        if path.starts_with(real.as_deref().unwrap_or(target)) {
            shown = host;
        }
    }
    shown
}

/// The files git reads first. A unit test never reads the machine's own.
fn roots(home: &Path) -> Vec<PathBuf> {
    let mut roots = vec![home.join(".gitconfig"), home.join(".config/git/config")];
    if !cfg!(test) {
        let var = |name| std::env::var_os(name).map(PathBuf::from);
        roots.push("/etc/gitconfig".into());
        roots.extend(var("XDG_CONFIG_HOME").map(|dir| dir.join("git/config")));
        roots.extend(var("GIT_CONFIG_GLOBAL"));
        roots.extend(var("GIT_CONFIG_SYSTEM"));
        roots.retain(|path| path.is_absolute());
    }
    roots
}

/// The files with secrets among `roots` and all they include.
fn find(home: &Path, roots: Vec<PathBuf>) -> Vec<Found> {
    let none = Replaced::new();
    read(home, roots)
        .iter()
        .filter_map(|(path, config)| found(path, config.as_ref(), &none))
        .collect()
}

/// What to show of a file in place of its secrets, if it has any. `config` is `None` for a file
/// that can't be parsed.
fn found(path: &Path, config: Option<&Config>, replaced: &Replaced) -> Option<Found> {
    let (text, keys, network) = match config {
        Some(config) => clean(config, replaced),
        None => {
            let whole = "the whole file: it can't be parsed".to_owned();
            (Vec::new(), BTreeSet::from([whole]), false)
        }
    };
    (!keys.is_empty()).then(|| Found {
        path: path.to_owned(),
        text,
        keys,
        network,
    })
}

/// The files of `roots` and all they include, by real path and `None` for one that can't be
/// parsed, whether or not the condition of an `includeIf` holds now: the agent can read the file
/// either way.
fn read(home: &Path, roots: Vec<PathBuf>) -> BTreeMap<PathBuf, Option<Config>> {
    let mut files = BTreeMap::new();
    let mut seen = BTreeSet::new();
    let mut queue = VecDeque::from(roots);
    while let Some(path) = queue.pop_front() {
        let Ok(real) = roomia_platform::fs::canonicalize(&path) else {
            continue;
        };
        // A relative include counts from the folder of the name git opened, so a file reached by
        // two names is read once for each.
        let Some(Ok(dir)) = path.parent().map(roomia_platform::fs::canonicalize) else {
            continue;
        };
        // A device or a pipe holds no config, and reading one could hang.
        let Some(meta) = fs::metadata(&real).ok().filter(fs::Metadata::is_file) else {
            continue;
        };
        if !seen.insert((real.clone(), dir.clone())) {
            continue;
        }
        let bytes = if meta.len() > MAX_SIZE {
            None
        } else {
            match fs::read(&real) {
                Ok(bytes) => Some(bytes),
                // The agent runs as the same user, so it can't read the file either.
                Err(error) if error.kind() == io::ErrorKind::PermissionDenied => continue,
                Err(_) => None,
            }
        };
        let Some(config) = bytes.as_deref().and_then(parse) else {
            files.entry(real).or_insert(None);
            continue;
        };
        for value in config.entries.iter().filter_map(Entry::include) {
            match include_path(home, &dir, value) {
                Some(path) => queue.push_back(path),
                None => eprintln!(
                    "roomia: an include in {} is relative to another user or to git's own \
                     folder, so it was not checked for secrets",
                    real.display()
                ),
            }
        }
        files.entry(real).or_insert(Some(config));
    }
    files
}

/// The file an include names, or `None` for the forms only git can resolve.
fn include_path(home: &Path, dir: &Path, value: &[u8]) -> Option<PathBuf> {
    let path = roomia_platform::fs::path_from_bytes(value);
    if let Ok(rest) = path.strip_prefix("~") {
        return Some(home.join(rest));
    }
    (!value.starts_with(b"~") && !value.starts_with(b"%(prefix)")).then(|| dir.join(path))
}

/// The config without its secrets, the keys left out, and whether git uses one of those to reach
/// a remote. Comments are dropped too: a key that was commented out can still hold a token. The
/// entries in `replaced` stand in for those at their index, so git doesn't miss the secret.
fn clean(config: &Config, replaced: &Replaced) -> (Vec<u8>, BTreeSet<String>, bool) {
    let mut keys = BTreeSet::new();
    let mut network = false;
    let mut kept: Vec<&Entry> = Vec::new();
    for (index, entry) in config.entries.iter().enumerate() {
        if let Some(new) = replaced.get(&index) {
            if entry.is_secret() {
                keys.insert(entry.label());
            }
            kept.extend(new);
        } else if entry.is_secret() {
            keys.insert(entry.label());
            network |= entry.is_network();
        } else {
            kept.push(entry);
        }
    }
    if config
        .comments
        .iter()
        .any(|text| holds_secret(&String::from_utf8_lossy(text), false))
    {
        keys.insert("a comment".to_owned());
    }
    (render(&kept), keys, network)
}

/// Sections of git itself, where a long random word is a key id, a branch or a commit.
const KNOWN_SECTIONS: &str = "add advice alias am apply author blame branch browser checkout \
    clean clone color column commit committer core credential diff difftool extensions feature \
    fetch filter format fsck gc gpg grep gui help http i18n imap include includeif index init \
    interactive lfs log mailmap maintenance merge mergetool notes pack pager pretty protocol \
    pull push rebase receive remote rerere safe sendemail sequence stash status submodule tag \
    tar trailer transfer uploadpack url user versionsort web worktree";

/// Sections whose keys git uses to reach a remote.
const NETWORK_SECTIONS: &str = "branch credential http https lfs remote submodule url";

/// Parts of a key's name that say its value is a secret.
const SECRET_WORDS: &str = "pass pwd token secret apikey api-key privatekey private-key \
    accesskey access-key cookie";

/// Keys with a secret's name whose value is a path.
const PATH_KEYS: &[(&str, &str)] = &[("core", "askpass"), ("http", "cookiefile")];

/// Text that holds a secret whatever its key.
static SECRET_TEXT: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        // A password in a URL.
        r#"://[^\s/@:"']*:[^\s@"']+@"#,
        // Tokens by their issuer's prefix.
        r"\b(gh[opusr]_|github_pat_|gl(pat|dt|rt|cbt|ptt|ft|soat)-|xox[a-z]-|AKIA|ASIA|ATATT|ATBB|hf_|npm_|pypi-|eyJ|AIza)[A-Za-z0-9_-]{16,}",
        r"-----BEGIN [A-Z ]*PRIVATE KEY",
        // `password=x`, `PRIVATE-TOKEN: x`, `--token x`, `Bearer x`.
        r#"(?i)(passw(or)?d|passphrase|pwd|pass|token|secret|api[-_]?key|private[-_]?key|access[-_]?key|authorization|cookie)["']?\s*[=:]\s*[^\s=:]"#,
        r"(?i)--?(passw(or)?d|pass|token|secret|api-?key)\s+\S",
        r"(?i)\b(bearer|basic)\s+[a-z0-9+/._=-]{8,}",
        r"(?i)\bsshpass\s+-p",
    ])
    .unwrap()
});

/// The user name of a URL without a password, where some hosts take a token.
static URL_USER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"://([^\s/@:"']+)@"#).unwrap());

/// Whether `text` holds a secret. `any_word` also counts a long random word.
fn holds_secret(text: &str, any_word: bool) -> bool {
    SECRET_TEXT.is_match(text)
        || URL_USER
            .captures_iter(text)
            .any(|user| is_random(user.get(1).map_or("", |user| user.as_str())))
        || (any_word
            && text
                .split(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ':'))
                .any(is_random))
}

fn is_random(word: &str) -> bool {
    word.len() >= 20
        && !word.starts_with('/')
        && word
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_-+/=".contains(&b))
        && word.bytes().any(|b| b.is_ascii_digit())
        && word.bytes().any(|b| b.is_ascii_alphabetic())
}

fn names_secret(name: &str) -> bool {
    SECRET_WORDS
        .split_whitespace()
        .any(|word| name.contains(word))
}

fn listed_in(list: &str, name: &str) -> bool {
    list.split_whitespace().any(|item| item == name)
}

/// Entries to write in place of the one at each index of a file.
pub(super) type Replaced = BTreeMap<usize, Vec<Entry>>;

/// One `key = value`, its section and key in lower case and its value unescaped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Entry {
    pub section: String,
    pub sub: Option<Vec<u8>>,
    pub key: String,
    /// `None` for a key alone, which means true.
    pub value: Option<Vec<u8>>,
}

impl Entry {
    fn include(&self) -> Option<&[u8]> {
        let includes = match self.section.as_str() {
            "include" => self.sub.is_none(),
            "includeif" => self.sub.is_some(),
            _ => false,
        };
        self.value
            .as_deref()
            .filter(|_| includes && self.key == "path")
    }

    fn label(&self) -> String {
        let sub = if self.sub.is_some() { ".*" } else { "" };
        format!("{}{sub}.{}", self.section, self.key)
    }

    pub(super) fn is_network(&self) -> bool {
        listed_in(NETWORK_SECTIONS, &self.section)
            || (self.section == "core" && matches!(self.key.as_str(), "sshcommand" | "gitproxy"))
    }

    pub(super) fn is_secret(&self) -> bool {
        let lossy = |bytes: &Option<Vec<u8>>| {
            String::from_utf8_lossy(bytes.as_deref().unwrap_or_default()).into_owned()
        };
        let (section, key) = (self.section.as_str(), self.key.as_str());
        let (sub, mut value) = (lossy(&self.sub), lossy(&self.value));
        let known = listed_in(KNOWN_SECTIONS, section);
        // An alias has any name its user likes.
        let named = section != "alias"
            && ((names_secret(key) && !PATH_KEYS.contains(&(section, key)))
                || (!known
                    && (matches!(key, "key" | "pat" | "auth" | "pin")
                        || names_secret(section)
                        || names_secret(&sub.to_lowercase()))));
        let switch = ["", "true", "false", "yes", "no", "on", "off", "0", "1"]
            .contains(&value.to_lowercase().as_str());
        if (named && !switch) || (section == "http" && key == "extraheader" && !value.is_empty()) {
            return true;
        }
        let helper = section == "credential" && key == "helper";
        // An inline helper is a shell script: only a plain command line is known to hold nothing.
        if helper
            && value.starts_with('!')
            && value
                .replace("$@", "")
                .contains(['$', '=', ';', '{', '|', '&', '`', '(', '<', '>', '\n'])
        {
            return true;
        }
        // A proxy may leave out the `http://`.
        if key.contains("proxy") && !value.contains("://") {
            value.insert_str(0, "http://");
        }
        holds_secret(&value, !known || helper) || holds_secret(&sub, !known)
    }
}

#[derive(Debug, Default)]
pub(super) struct Config {
    pub entries: Vec<Entry>,
    comments: Vec<Vec<u8>>,
}

/// Reads a config as git does, or `None` where git would report a bad line.
pub(super) fn parse(bytes: &[u8]) -> Option<Config> {
    if bytes.contains(&0) {
        return None;
    }
    let mut input = Input(bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes));
    let mut config = Config::default();
    let mut header = None;
    while let Some(byte) = input.next() {
        match byte {
            b'#' | b';' => config.comments.push(input.line()),
            b'[' => header = Some(input.header()?),
            byte if byte.is_ascii_whitespace() => {}
            byte if byte.is_ascii_alphabetic() => {
                let (section, sub) = header.clone()?;
                let (key, value) = input.entry(byte, &mut config.comments)?;
                config.entries.push(Entry {
                    section,
                    sub,
                    key,
                    value,
                });
            }
            _ => return None,
        }
    }
    Some(config)
}

struct Input<'a>(&'a [u8]);

impl Input<'_> {
    /// The next byte, a CRLF as one line end.
    fn next(&mut self) -> Option<u8> {
        if let Some(rest) = self.0.strip_prefix(b"\r\n") {
            self.0 = rest;
            return Some(b'\n');
        }
        let (&byte, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(byte)
    }

    fn line(&mut self) -> Vec<u8> {
        std::iter::from_fn(|| self.next().filter(|byte| *byte != b'\n')).collect()
    }

    /// The rest of `[section]`, `[section "sub"]` or the old `[section.sub]`.
    fn header(&mut self) -> Option<(String, Option<Vec<u8>>)> {
        let mut name = String::new();
        let quoted = loop {
            match self.next()? {
                b']' => break None,
                b' ' | b'\t' => break Some(self.subsection()?),
                byte if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.') => {
                    name.push(byte.to_ascii_lowercase().into());
                }
                _ => return None,
            }
        };
        let dotted = name
            .split_once('.')
            .map(|(section, sub)| (section.to_owned(), sub.as_bytes().to_vec()));
        Some(match (dotted, quoted) {
            (None, quoted) => (name, quoted),
            (Some((section, sub)), None) => (section, Some(sub)),
            (Some((section, mut sub)), Some(quoted)) => {
                sub.push(b'.');
                sub.extend(quoted);
                (section, Some(sub))
            }
        })
    }

    fn subsection(&mut self) -> Option<Vec<u8>> {
        let mut byte = self.next()?;
        while matches!(byte, b' ' | b'\t') {
            byte = self.next()?;
        }
        if byte != b'"' {
            return None;
        }
        let mut sub = Vec::new();
        loop {
            let byte = match self.next()? {
                b'"' => break,
                b'\\' => self.next()?,
                byte => byte,
            };
            if byte == b'\n' {
                return None;
            }
            sub.push(byte);
        }
        (self.next()? == b']').then_some(sub)
    }

    fn entry(
        &mut self,
        first: u8,
        comments: &mut Vec<Vec<u8>>,
    ) -> Option<(String, Option<Vec<u8>>)> {
        let mut key = String::from(char::from(first.to_ascii_lowercase()));
        let mut next = self.next();
        while let Some(byte) = next.filter(|b| b.is_ascii_alphanumeric() || *b == b'-') {
            key.push(byte.to_ascii_lowercase().into());
            next = self.next();
        }
        while matches!(next, Some(b' ' | b'\t')) {
            next = self.next();
        }
        match next {
            None | Some(b'\n') => Some((key, None)),
            Some(b'=') => Some((key, Some(self.value(comments)?))),
            Some(_) => None,
        }
    }

    fn value(&mut self, comments: &mut Vec<Vec<u8>>) -> Option<Vec<u8>> {
        let mut value = Vec::new();
        let mut quoted = false;
        // Where the unquoted spaces at the end start.
        let mut end = None;
        loop {
            // The end of the file ends the line too.
            let mut byte = self.next().unwrap_or(b'\n');
            match byte {
                b'\n' if quoted => return None,
                b'\n' => break,
                b'#' | b';' if !quoted => {
                    comments.push(self.line());
                    break;
                }
                byte if byte.is_ascii_whitespace() && !quoted => {
                    if !value.is_empty() {
                        end.get_or_insert(value.len());
                        value.push(byte);
                    }
                    continue;
                }
                b'"' => {
                    end = None;
                    quoted = !quoted;
                    continue;
                }
                b'\\' => {
                    byte = match self.next().unwrap_or(b'\n') {
                        b'\n' => continue,
                        b'n' => b'\n',
                        b't' => b'\t',
                        b'b' => 8,
                        byte @ (b'\\' | b'"') => byte,
                        _ => return None,
                    };
                }
                _ => {}
            }
            end = None;
            value.push(byte);
        }
        value.truncate(end.unwrap_or(value.len()));
        Some(value)
    }
}

fn render(entries: &[&Entry]) -> Vec<u8> {
    fn quote(out: &mut Vec<u8>, text: &[u8]) {
        out.push(b'"');
        for &byte in text {
            match byte {
                b'\\' | b'"' => out.extend([b'\\', byte]),
                b'\n' => out.extend(b"\\n"),
                byte => out.push(byte),
            }
        }
        out.push(b'"');
    }
    let mut out = Vec::new();
    let mut last = None;
    for entry in entries {
        let header = Some((&entry.section, &entry.sub));
        if last != header {
            last = header;
            out.push(b'[');
            out.extend(entry.section.as_bytes());
            if let Some(sub) = &entry.sub {
                out.push(b' ');
                quote(&mut out, sub);
            }
            out.extend(b"]\n");
        }
        out.push(b'\t');
        out.extend(entry.key.as_bytes());
        if let Some(value) = &entry.value {
            out.extend(b" = ");
            quote(&mut out, value);
        }
        out.push(b'\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use anyhow::Result;

    use super::*;

    /// Every secret here is made up and holds `FAKE`.
    const CONFIG: &str = r#"# old: token = FAKE-in-a-comment
[user]
	name = Ada "L." \
Lovelace ; the author
	email = ada@example.invalid
	signingKey = 0123456789ABCDEF0123456789ABCDEF01234567
[Core] askPass = /usr/bin/ksshaskpass
	bare
[url "https://ada:FAKE@example.invalid/"]
	insteadOf = https://example.invalid/
[url "git@example.invalid:"]
	insteadOf = "ex:"
[http]
	extraHeader = "Authorization: Basic FAKE"
	proxySSLCertPasswordProtected = true
[http "https://example.invalid"]
	proxy = ada:FAKE@proxy.invalid:8080
[credential]
	helper =
	helper = "!f() { echo password=FAKE; }; f"
	helper = !gh auth git-credential
[sendemail]
	smtpPass = FAKE
	smtpUser = ada
[work.tools]
	deployId = FAKE0123456789abcdefFAKE
	color = blue
[includeIf "gitdir:~/work/"]
	path = work.inc
[alias]
	pass = "!echo \"a\\tb\""
"#;

    fn listed(config: &Config) -> Vec<String> {
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        let entry = |entry: &Entry| {
            let sub = entry.sub.as_deref().map(|sub| format!(".{}", text(sub)));
            let value = entry.value.as_deref().map(|v| format!("\n{}", text(v)));
            format!(
                "{}{}.{}{}",
                entry.section,
                sub.unwrap_or_default(),
                entry.key,
                value.unwrap_or_default()
            )
        };
        config.entries.iter().map(entry).collect()
    }

    /// What git itself reads from `text`, as `key\nvalue`.
    fn git_lists(text: &[u8]) -> Result<Vec<String>> {
        let dir = tempfile::tempdir()?;
        fs::write(dir.path().join("config"), text)?;
        let output = crate::test_git(dir.path())
            .args(["config", "--file", "config", "--list", "-z"])
            .output()?;
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout)?;
        Ok(text.split_terminator('\0').map(str::to_owned).collect())
    }

    #[test]
    fn a_cleaned_copy_keeps_all_but_the_secrets_in_order() -> Result<()> {
        let config = parse(CONFIG.as_bytes()).unwrap();
        let all = listed(&config);
        assert_eq!(all, git_lists(CONFIG.as_bytes())?);

        let (text, keys, network) = clean(&config, &Replaced::new());
        let kept: Vec<_> = all.into_iter().filter(|e| !e.contains("FAKE")).collect();
        assert_eq!(git_lists(&text)?, kept);
        assert_eq!(listed(&parse(&text).unwrap()), kept);
        assert!(!String::from_utf8(text)?.contains("FAKE"));
        assert!(network);
        let keys: Vec<_> = keys.iter().map(String::as_str).collect();
        assert_eq!(
            keys,
            [
                "a comment",
                "credential.helper",
                "http.*.proxy",
                "http.extraheader",
                "sendemail.smtppass",
                "url.*.insteadof",
                "work.*.deployid",
            ]
        );
        Ok(())
    }

    #[test]
    fn secrets_are_told_from_plain_settings() {
        let secret = |text: &str| parse(text.as_bytes()).unwrap().entries[0].is_secret();
        for text in [
            "[remote \"o\"]\nurl = https://ghp_FAKEfakeFAKEfake0000@github.com/a/b",
            "[remote \"o\"]\nurl = https://FAKE0123456789abcdef@example.invalid/a",
            "[remote \"o\"]\npushurl = https://a:FAKE@example.invalid/a",
            "[http]\nproxy = socks5://a:FAKE@proxy.invalid",
            "[imap]\npass = FAKE",
            "[github]\noauth-token = FAKE",
            "[tool \"secrets\"]\nvalue = FAKE",
            "[tool]\nkey = FAKE",
            "[alias]\nx = !curl -H 'PRIVATE-TOKEN: FAKE' https://example.invalid",
            "[core]\nsshCommand = sshpass -p FAKE ssh",
            "[credential]\nhelper = !/bin/helper --token FAKE",
        ] {
            assert!(secret(text), "{text}");
        }
        for text in [
            "[remote \"o\"]\nurl = ssh://git@example.invalid:22/a/b",
            "[remote \"o\"]\nurl = https://ada@example.invalid/a",
            "[http]\nproxy = proxy.invalid:8080",
            "[http]\ncookieFile = ~/.gitcookies",
            "[http]\nextraHeader =",
            "[credential]\nhelper = !aws codecommit credential-helper $@",
            "[credential]\nhelper = cache --timeout=3600",
            "[credential \"https://example.invalid\"]\nusername = ada",
            "[filter \"lfs\"]\nprocess = git-lfs filter-process",
            "[branch \"x\"]\nmerge = refs/heads/feature-0123456789",
            "[trailer \"sign\"]\nkey = Signed-off-by",
            "[delta]\nsyntax-theme = Dracula",
        ] {
            assert!(!secret(text), "{text}");
        }
    }

    #[test]
    fn a_file_git_would_refuse_is_not_parsed() {
        for text in [
            "name = x",
            "[a\nb = c",
            "[a \"b]\n",
            "[a]\nb = \"open",
            "[a]\nb = \\x",
            "[a]\nb c",
            "[a]\n-----BEGIN",
            "[a]\nb = \0",
        ] {
            assert!(parse(text.as_bytes()).is_none(), "{text:?}");
        }
        let crlf = parse(b"\xef\xbb\xbf[a]\r\nb = c\r\nd").unwrap();
        assert_eq!(listed(&crlf), ["a.b\nc", "a.d"]);
    }

    #[test]
    fn every_included_file_is_checked_and_covered_by_the_rule() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = roomia_platform::fs::canonicalize(temp.path())?;
        fs::create_dir_all(home.join(".config/git"))?;
        fs::create_dir(home.join("inc"))?;
        let write = |name: &str, text: &str| fs::write(home.join(name), text);
        write(
            ".gitconfig",
            "[include]\npath = inc/mail\n[includeIf \"gitdir:/nowhere/\"]\npath = ~/inc/net\n",
        )?;
        // Files that include each other end.
        write(
            "inc/mail",
            "[sendemail]\nsmtpPass = FAKE\n[include]\npath = ../.gitconfig\n",
        )?;
        write(
            "inc/net",
            "[http]\nextraHeader = X: FAKE\n[include]\npath = missing\n",
        )?;
        write(".config/git/config", "[include]\npath = ../../inc/bad\n")?;
        write("inc/bad", "FAKE")?;

        let covered = |cover, shown: &dyn Fn(&Path) -> bool| -> Vec<_> {
            to_cover(&home, None, cover, shown)
                .into_iter()
                .inspect(|file| assert!(!String::from_utf8_lossy(&file.text).contains("FAKE")))
                .map(|file| file.path.strip_prefix(home.join("inc")).unwrap().to_owned())
                .collect()
        };
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        let all = |_: &Path| true;
        let found = covered(Cover::Always, &all);
        assert_eq!(found, paths(&["bad", "mail", "net"]));
        let found = covered(Cover::UnlessNetwork, &all);
        assert_eq!(found, paths(&["bad", "mail"]));
        assert!(covered(Cover::Never, &all).is_empty());
        assert!(covered(Cover::Always, &|_| false).is_empty());
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_gate_reads_the_user_names_of_a_worktrees_remotes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = roomia_platform::fs::canonicalize(temp.path())?;
        let git = home.join("main/.git");
        let admin = git.join("worktrees/job");
        let job = home.join("job");
        fs::create_dir_all(&admin)?;
        fs::create_dir_all(job.join("src"))?;
        let header = "[http \"https://h.invalid\"]\nextraHeader = X: FAKE\n";
        fs::write(home.join(".gitconfig"), header)?;
        let remote = "[remote \"o\"]\nurl = https://org@h.invalid/a\n";
        fs::write(git.join("config"), remote)?;
        fs::write(admin.join("commondir"), "../..\n")?;
        fs::write(job.join(".git"), format!("gitdir: {}\n", admin.display()))?;
        for workspace in [home.join("main"), job.join("src")] {
            let files = read(&home, repo_roots(&workspace));
            let paths: Vec<_> = files.into_keys().collect();
            assert_eq!(paths, [git.join("config")], "{}", workspace.display());
        }

        let curl = roomia_platform::programs::command("curl");
        if !Path::new(curl.get_program()).is_file() {
            eprintln!("skipping: the gate needs curl to serve a URL");
            return Ok(());
        }
        let gated = to_gate(&home, &job, None, true, true, |_| true);
        assert!(gated.urls && gated.alive.is_some());
        let text = String::from_utf8(gated.files[0].text.clone())?;
        let rewrite = "insteadof = \"https://org@h.invalid/\"";
        assert!(text.contains(rewrite), "{text}");
        assert!(!text.contains("FAKE"), "{text}");
        // Where cargo must keep its own git, the file stays as it is.
        let gated = to_gate(&home, &job, None, true, false, |_| true);
        assert!(!gated.urls && gated.alive.is_none() && gated.files.is_empty());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_covered_at_the_file_it_points_to() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = roomia_platform::fs::canonicalize(temp.path())?;
        fs::create_dir(home.join("dotfiles"))?;
        let real = home.join("dotfiles/git");
        // Relative to the link's folder, as git takes it.
        fs::write(&real, "[imap]\npass = FAKE\n[include]\npath = more\n")?;
        fs::write(home.join("more"), "[imap]\npass = FAKE\n")?;
        std::os::unix::fs::symlink(&real, home.join(".gitconfig"))?;
        let files = to_cover(&home, None, Cover::Always, |_| true);
        let paths: Vec<_> = files.into_iter().map(|file| file.path).collect();
        assert_eq!(paths, [real, home.join("more")]);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn a_config_file_of_a_writable_workspace_stays_as_it_is() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = roomia_platform::fs::canonicalize(temp.path())?;
        let dotfiles = home.join("dotfiles");
        fs::create_dir(&dotfiles)?;
        let real = dotfiles.join("gitconfig");
        fs::write(&real, "[imap]\npass = FAKE\n[include]\npath = ~/more\n")?;
        std::os::unix::fs::symlink(&real, home.join(".gitconfig"))?;
        let more = home.join("more");
        fs::write(&more, "[imap]\npass = FAKE\n")?;

        let covered = |flag: &str| -> Vec<PathBuf> {
            let (root, dir) = (OsStr::new("/"), dotfiles.as_os_str());
            let args: [&OsStr; 6] = [
                OsStr::new("--ro-bind"),
                root,
                root,
                OsStr::new(flag),
                dir,
                dir,
            ];
            let kept = writable(args, &dotfiles);
            let files = to_cover(&home, kept.as_deref(), Cover::Always, |path| {
                shows(args, path)
            });
            files.into_iter().map(|file| file.path).collect()
        };
        assert_eq!(covered("--bind"), std::slice::from_ref(&more));
        assert_eq!(covered("--ro-bind"), [real, more]);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_gate_leaves_a_config_file_of_a_writable_workspace() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let home = roomia_platform::fs::canonicalize(temp.path())?;
        let dotfiles = home.join("dotfiles");
        fs::create_dir(&dotfiles)?;
        let real = dotfiles.join("gitconfig");
        let proxy = "[http]\nproxy = ada:FAKE@proxy.invalid:8080\n";
        fs::write(&real, proxy)?;
        std::os::unix::fs::symlink(&real, home.join(".gitconfig"))?;
        let gated = |kept: Option<&Path>| to_gate(&home, &dotfiles, kept, true, true, |_| true);
        let outside = gated(None);
        assert!(outside.alive.is_some());
        assert_eq!(outside.files[0].path, real);
        let inside = gated(Some(&dotfiles));
        assert!(inside.alive.is_none() && inside.files.is_empty());

        // Its settings still count for the other files.
        fs::write(&real, "[http]\nproxyAuthMethod = ntlm\n")?;
        fs::create_dir_all(home.join(".config/git"))?;
        fs::write(home.join(".config/git/config"), proxy)?;
        assert!(gated(Some(&dotfiles)).alive.is_none());
        fs::write(&real, "[user]\nname = Ada\n")?;
        assert!(gated(Some(&dotfiles)).alive.is_some());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn the_last_mount_decides_whether_a_file_shows() {
        let shown = |args: &[&str]| {
            shows(
                args.iter().map(OsStr::new),
                Path::new("/no-such/home/.gitconfig"),
            )
        };
        assert!(!shown(&[]));
        assert!(shown(&["--ro-bind", "/", "/", "--tmpfs", "/no-such/tmp"]));
        let private = ["--ro-bind", "/", "/", "--tmpfs", "/no-such/home"];
        assert!(!shown(&private));
        let back = ["--bind", "/no-such/home", "/no-such/home"];
        assert!(shown(&[&private[..], &back[..]].concat()));
        let masked = ["--ro-bind", "/dev/null", "/no-such/home/.gitconfig"];
        assert!(!shown(&[&back[..], &masked[..]].concat()));
    }
}
