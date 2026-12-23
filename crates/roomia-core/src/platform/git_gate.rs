//! Adds the secrets left out of the sandbox's git config (#292) to git's own requests, from
//! outside the sandbox. The cleaned config sends the affected URLs, and a proxy with a password,
//! to a listener on 127.0.0.1 with a login of its own for each job. The gate is not a general
//! HTTP client: it passes on only git's smart HTTP requests and `CONNECT`, and returns only what
//! git needs of an answer, so a server's error page can't show the agent what was added.
//! Nothing here prints a value.

use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    process::{Child, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use roomia_platform::programs;

use super::git_config::{Entry, Replaced};

const MAX_HEAD: u64 = 64 * 1024;
const HEAD_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a proxy may take to answer `CONNECT`: long, since it may wait for the server itself.
const PROXY_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const MAX_CONNECTIONS: usize = 64;
/// A larger request is streamed instead of given to curl whole.
const MAX_WHOLE_BODY: u64 = 16 * 1024 * 1024;

const UPLOAD: &str = "git-upload-pack";
const RECEIVE: &str = "git-receive-pack";

/// The `http.*` settings the gate can ignore. With any other (a proxy, a certificate, cookies),
/// its own requests could differ from git's, so it serves no URL.
const PLAIN_HTTP_KEYS: &[&str] = &[
    "extraheader",
    "followredirects",
    "getanyfile",
    "lowspeedlimit",
    "lowspeedtime",
    "maxrequests",
    "minsessions",
    "noepsv",
    "postbuffer",
    "receivepack",
    "uploadpack",
    "useragent",
    "version",
];

/// Headers that would change where a request goes or how it is framed.
const FRAMING_HEADERS: &[&str] = &[
    "connection",
    "content-encoding",
    "content-length",
    "content-type",
    "expect",
    "host",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

/// An `https` URL as git's config names it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Url {
    /// `https://host[:port]`, in lower case and without the default port.
    origin: String,
    user: Option<String>,
    password: Option<String>,
    /// As written, so it may be empty.
    path: String,
}

impl Url {
    /// `None` for all but a plain `https` URL: the gate adds no secret to an unencrypted request,
    /// and a pattern such as `https://*.example.com` can't be sent to it.
    fn parse(text: &[u8]) -> Option<Self> {
        let rest = std::str::from_utf8(text).ok()?.strip_prefix("https://")?;
        let (authority, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let (user, password, host, port) = parse_authority(authority)?;
        if !path.is_empty() && !is_safe_path(path) {
            return None;
        }
        let port = port
            .filter(|port| *port != 443)
            .map_or_else(String::new, |port| format!(":{port}"));
        Some(Self {
            origin: format!("https://{host}{port}"),
            user,
            password,
            path: path.to_owned(),
        })
    }

    /// The path as git compares a scope: without the slash at its end.
    fn scope(&self) -> &str {
        self.path.strip_suffix('/').unwrap_or(&self.path)
    }
}

type Authority = (Option<String>, Option<String>, String, Option<u16>);

/// The user, password, host and port of `user:password@host:port`.
fn parse_authority(text: &str) -> Option<Authority> {
    let (login, address) = match text.split_once('@') {
        Some((login, address)) => (Some(login), address),
        None => (None, text),
    };
    let (host, port) = match address.split_once(':') {
        Some((host, port)) => (host, Some(port.parse().ok()?)),
        None => (address, None),
    };
    let plain = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-');
    if host.is_empty() || !host.bytes().all(plain) {
        return None;
    }
    let (user, password) = match login.map(|login| login.split_once(':').ok_or(login)) {
        Some(Ok((user, password))) => (Some(decode(user)?), Some(decode(password)?)),
        Some(Err(user)) => (Some(decode(user)?), None),
        None => (None, None),
    };
    // Basic authentication ends the user name at the first colon.
    if user.as_ref().is_some_and(|user| user.contains(':')) {
        return None;
    }
    Some((user, password, host.to_ascii_lowercase(), port))
}

/// `text` with its `%XX` bytes decoded, when that is text without control characters.
fn decode(text: &str) -> Option<String> {
    let mut bytes = Vec::new();
    let mut rest = text.as_bytes();
    while let Some((&byte, after)) = rest.split_first() {
        rest = after;
        if byte == b'%' {
            let (hex, after) = rest.split_at_checked(2)?;
            bytes.push(u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()?);
            rest = after;
        } else {
            bytes.push(byte);
        }
    }
    String::from_utf8(bytes)
        .ok()
        .filter(|text| !text.contains(char::is_control))
}

/// Whether a server reads `path` as it is written: no `..`, plain or encoded, that would lead out
/// of a scope the path seems to be in.
fn is_safe_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    path.starts_with('/')
        && path
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'\\' | b'?' | b'#' | b'"' | b';'))
        && !["%2e", "%2f", "%5c", "%25", "%00", "%3b"]
            .iter()
            .any(|code| lower.contains(code))
        && !path.split('/').any(|part| part == "." || part == "..")
}

/// One `http.extraHeader` of a file, in the file's order.
#[derive(Clone, Debug)]
struct HeaderRule {
    index: usize,
    /// `None` for every URL.
    scope: Option<Url>,
    /// `None` for the empty value, which drops the headers before it.
    value: Option<String>,
}

/// The `http.extraHeader` rules in `entries`, or `None` when the gate can't apply one as git does.
/// A header for every URL is one of those: the agent could name a server of its own and read it.
fn header_rules(entries: &[Entry]) -> Option<Vec<HeaderRule>> {
    let mut rules = Vec::new();
    for (index, entry) in entries.iter().enumerate().filter(|(_, e)| is_header(e)) {
        let scope = match &entry.sub {
            Some(sub) => Some(Url::parse(sub).filter(|scope| scope.user.is_none())?),
            None => None,
        };
        let value = match entry.value.as_deref().unwrap_or_default() {
            [] => None,
            _ if scope.is_none() => return None,
            value => Some(valid_header(value)?),
        };
        rules.push(HeaderRule {
            index,
            scope,
            value,
        });
    }
    Some(rules)
}

fn valid_header(value: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(value).ok()?;
    let (name, _) = text.split_once(':')?;
    let token = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
    let lower = name.to_ascii_lowercase();
    (!name.is_empty()
        && name.bytes().all(token)
        && !FRAMING_HEADERS.contains(&lower.as_str())
        && !lower.starts_with("proxy-")
        && !text.contains(char::is_control))
    .then(|| text.to_owned())
}

/// The headers git would add for the repository at `origin` and `repo`: a rule applies to its own
/// path and those below it, and not after one for a longer path.
fn headers_for<'a>(rules: &'a [HeaderRule], origin: &str, repo: &str) -> Vec<&'a str> {
    let mut best = 0;
    let mut headers = Vec::new();
    for rule in rules {
        let size = match &rule.scope {
            None => 0,
            Some(scope) => {
                let path = scope.scope();
                let below = repo
                    .strip_prefix(path)
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
                if scope.origin != origin || !below {
                    continue;
                }
                path.len() + 1
            }
        };
        if size < best {
            continue;
        }
        best = size;
        match &rule.value {
            Some(value) => headers.push(value.as_str()),
            None => headers.clear(),
        }
    }
    headers
}

/// The paths at `origin` a header is for, each as [`Url::scope`]. The gate gets only the URLs
/// below them: for the rest of the server git itself asks for a login, which it can't do through
/// the gate.
fn header_paths<'a>(rules: &'a [HeaderRule], origin: &str) -> BTreeSet<&'a str> {
    rules
        .iter()
        .filter(|rule| rule.value.is_some())
        .filter_map(|rule| rule.scope.as_ref())
        .filter(|scope| scope.origin == origin)
        .map(Url::scope)
        .collect()
}

/// Whether `path` is below `scope`, not only a name that starts the same.
fn is_below(path: &str, scope: &str) -> bool {
    path.strip_prefix(scope)
        .is_some_and(|rest| rest.starts_with('/'))
}

/// Whether no URL below the headers' paths at `origin` loses anything by the gate. One does where
/// a later rule drops the headers, and where git would still ask a credential helper (`helper`),
/// since only an `Authorization` header takes the place of a login. A header for one repository
/// can't be served either: a rewrite for its URL would also catch those that only start the same.
fn can_serve(rules: &[HeaderRule], origin: &str, helper: bool) -> bool {
    let paths = header_paths(rules, origin);
    rules
        .iter()
        .filter_map(|rule| rule.scope.as_ref())
        .filter(|scope| scope.origin == origin)
        .map(Url::scope)
        .all(|path| {
            let inside = paths.iter().any(|scope| is_below(path, scope));
            if !inside && !paths.contains(path) {
                return true;
            }
            let headers = headers_for(rules, origin, path);
            let login = headers.iter().any(|header| {
                let name = header.split(':').next().unwrap_or_default();
                name.eq_ignore_ascii_case("authorization")
            });
            !headers.is_empty() && (login || !helper) && (inside || !path.ends_with(".git"))
        })
}

/// Whether `entry` sets a credential helper that git may ask for a login to `origin`.
fn is_helper(entry: &Entry, origin: &str) -> bool {
    let scope = entry.sub.as_deref().and_then(Url::parse);
    entry.section == "credential"
        && entry.key == "helper"
        && entry.value.as_ref().is_some_and(|value| !value.is_empty())
        && scope.is_none_or(|scope| scope.origin == origin)
}

/// The starts of the URLs a header for `origin` applies to but that write the host in another way,
/// such as with a user name, each with its path on the server. Git compares `insteadOf` with a URL
/// as it is written, so the rewrite for `https://host/` misses `https://org@host/…`. The user name
/// isn't sent on: git itself uses it only to ask for a password. Outside the headers' paths git
/// still does that, without the gate.
///
/// `None` when a remote would lose its header or its login: one with a password, which is never
/// rewritten, one the gate can't read, or one at the very path of a header, where a rewrite would
/// also catch the repositories whose names only start the same.
fn named_urls(
    rules: &[HeaderRule],
    origin: &str,
    own: &[Entry],
    others: &[&Entry],
) -> Option<BTreeMap<String, String>> {
    let scopes = header_paths(rules, origin);
    let applies = |rule: &Entry, text: &str| {
        rule.section == "url" && rule.key == "insteadof" && text.starts_with(&value_of(rule))
    };
    let mut urls: BTreeMap<String, String> = BTreeMap::new();
    for entry in own.iter().chain(others.iter().copied()) {
        let is_remote = matches!(entry.section.as_str(), "remote" | "submodule" | "branch");
        for (text, is_remote) in [(&entry.sub, false), (&entry.value, is_remote)] {
            let text = String::from_utf8_lossy(text.as_deref().unwrap_or_default());
            let Some(rest) = text.strip_prefix("https://") else {
                continue;
            };
            let authority = rest.split('/').next().unwrap_or_default();
            let host = match authority.rsplit_once('@') {
                Some((_, host)) => host,
                None if is_remote => authority,
                None => continue,
            };
            let host = host.to_ascii_lowercase();
            let host = host.strip_suffix(":443").unwrap_or(&host);
            let origin_host = origin.strip_prefix("https://");
            // A rule of the user's for the URL already says where it goes.
            if origin_host != Some(host) || own.iter().any(|rule| applies(rule, &text)) {
                continue;
            }
            let Some(url) = Url::parse(text.as_bytes()) else {
                if is_remote {
                    return None;
                }
                continue;
            };
            let has_header = !headers_for(rules, origin, &url.path).is_empty();
            if url.password.is_some() {
                if is_remote && has_header {
                    return None;
                }
                continue;
            }
            let served = scopes.iter().any(|scope| is_below(&url.path, scope));
            if is_remote && has_header != served {
                return None;
            }
            // The rewrites for the host as `origin` writes it are made without this.
            if origin_host == Some(authority) {
                continue;
            }
            for scope in &scopes {
                let start = format!("https://{authority}{scope}/");
                if own.iter().any(|rule| applies(rule, &start)) {
                    continue;
                }
                // In another file, which may not apply where this one does.
                if others.iter().any(|rule| applies(rule, &start)) {
                    if is_remote {
                        return None;
                    }
                    continue;
                }
                urls.insert(start, format!("{scope}/"));
            }
        }
    }
    Some(urls)
}

fn is_header(entry: &Entry) -> bool {
    entry.section == "http" && entry.key == "extraheader"
}

fn is_rewrite(entry: &Entry) -> bool {
    entry.section == "url" && matches!(entry.key.as_str(), "insteadof" | "pushinsteadof")
}

fn value_of(entry: &Entry) -> String {
    String::from_utf8_lossy(entry.value.as_deref().unwrap_or_default()).into_owned()
}

/// Whether the gate can serve URLs beside this setting. Git LFS asks the server for its downloads
/// itself, and some servers answer with the login they were sent, so it can't use the gate.
fn is_plain(entry: &Entry) -> bool {
    let sub = entry.sub.as_deref();
    match entry.section.as_str() {
        "http" => PLAIN_HTTP_KEYS.contains(&entry.key.as_str()),
        "remote" => !entry.key.starts_with("proxy"),
        "protocol" => sub.is_some_and(|name| name != b"http"),
        "lfs" => false,
        "filter" => sub != Some(b"lfs".as_slice()),
        _ => true,
    }
}

/// Where the requests for `/N/…` go, and what they get.
#[derive(Debug)]
struct Route {
    origin: String,
    /// What the path must start with: the login belongs to a `url.<base>` with this path.
    prefix: String,
    login: Option<(String, String)>,
    headers: Vec<HeaderRule>,
}

/// An HTTP proxy with a login.
#[derive(Debug)]
struct Proxy {
    host: String,
    port: u16,
    login: String,
}

impl Proxy {
    /// `None` for another kind of proxy, such as SOCKS, or one without a password.
    fn parse(value: &str) -> Option<Self> {
        let rest = value.strip_prefix("http://").unwrap_or(value);
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        if rest.contains("://") {
            return None;
        }
        let (user, password, host, port) = parse_authority(rest)?;
        Some(Self {
            host,
            // curl's own default.
            port: port.unwrap_or(1080),
            login: base64(format!("{}:{}", user?, password?).as_bytes()),
        })
    }
}

fn base64(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let byte = |at: usize| u32::from(chunk.get(at).copied().unwrap_or(0));
        let bits = (byte(0) << 16) | (byte(1) << 8) | byte(2);
        for at in 0..4 {
            if at <= chunk.len() {
                out.push(DIGITS[(bits >> (18 - 6 * at)) as usize & 63].into());
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// A gate that listens but does not answer yet.
pub(super) struct Gate {
    listener: TcpListener,
    /// Whether routes are wanted and the host has the curl they need.
    curl: bool,
    shared: Shared,
}

struct Shared {
    address: SocketAddr,
    token: String,
    /// Whether the role may push.
    push: bool,
    routes: Vec<Route>,
    proxies: Vec<Proxy>,
    /// [`PROXY_TIMEOUT`], but for a test.
    proxy_timeout: Duration,
}

impl Gate {
    /// Without `urls` it serves only proxies.
    pub(super) fn open(push: bool, urls: bool) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let mut random = [0; 32];
        roomia_platform::random::fill(&mut random)?;
        let curl = programs::command("curl");
        Ok(Self {
            curl: urls && std::path::Path::new(curl.get_program()).is_file(),
            shared: Shared {
                address: listener.local_addr()?,
                token: random.iter().map(|byte| format!("{byte:02x}")).collect(),
                push,
                routes: Vec::new(),
                proxies: Vec::new(),
                proxy_timeout: PROXY_TIMEOUT,
            },
            listener,
        })
    }

    pub(super) fn is_empty(&self) -> bool {
        self.shared.routes.is_empty() && self.shared.proxies.is_empty()
    }

    pub(super) fn has_routes(&self) -> bool {
        !self.shared.routes.is_empty()
    }

    /// For each config file, the entries that send git to the gate in place of those with a
    /// secret. A file gets none when it holds a secret for the network that the gate can't add.
    /// `repo` is the workspace's own config, which gets no entries but counts like any other file:
    /// git reads it too.
    pub(super) fn plan(&mut self, files: &[&[Entry]], repo: &[Entry]) -> Vec<Replaced> {
        let plain = self.curl && files.iter().copied().flatten().chain(repo).all(is_plain);
        let mut plans = Vec::new();
        for (index, entries) in files.iter().enumerate() {
            let others: Vec<&Entry> = files
                .iter()
                .enumerate()
                .filter(|(other, _)| *other != index)
                .flat_map(|(_, entries)| entries.iter())
                .collect();
            let plan = self.plan_file(entries, &others, repo, plain);
            plans.push(plan.unwrap_or_default());
        }
        plans
    }

    /// An included file may not apply everywhere, so what the gate adds for one file never
    /// depends on `others`: where they would matter, the file is left alone.
    fn plan_file(
        &mut self,
        entries: &[Entry],
        others: &[&Entry],
        repo: &[Entry],
        plain: bool,
    ) -> Option<Replaced> {
        let needed = |entry: &Entry| entry.is_secret() && entry.is_network();
        if !entries.iter().any(needed) {
            return None;
        }
        let shared = &self.shared;
        let mut replaced = Replaced::new();
        let (mut routes, mut proxies) = (Vec::new(), Vec::new());
        let headers = header_rules(entries)?;
        let origins: BTreeSet<&str> = headers
            .iter()
            .filter(|rule| rule.value.is_some())
            .filter_map(|rule| Some(rule.scope.as_ref()?.origin.as_str()))
            .collect();
        let rewrite = |route: usize, path: &str, key: &str, value: Vec<u8>| Entry {
            section: "url".to_owned(),
            sub: Some(format!("http://{}/{route}{path}", shared.address).into_bytes()),
            key: key.to_owned(),
            value: Some(value),
        };
        let every = || entries.iter().chain(others.iter().copied()).chain(repo);

        for (index, entry) in entries.iter().enumerate() {
            if is_header(entry) {
                if entry.value.as_ref().is_some_and(|value| !value.is_empty()) {
                    replaced.insert(index, Vec::new());
                }
            } else if is_rewrite(entry) {
                let Some(base) = entry.sub.as_deref().and_then(Url::parse) else {
                    continue;
                };
                let login = match (base.user, base.password) {
                    (Some(user), Some(password)) => Some((user, password)),
                    _ if entry.is_secret() => return None,
                    _ if !origins.contains(base.origin.as_str()) => continue,
                    _ => None,
                };
                let number = shared.routes.len() + routes.len();
                let value = entry.value.clone()?;
                let paths = header_paths(&headers, &base.origin);
                let whole =
                    login.is_some() || paths.iter().any(|scope| is_below(&base.path, scope));
                let mut new = Vec::new();
                if whole {
                    new.push(rewrite(number, &base.path, &entry.key, value));
                } else {
                    // The rule stays for the rest of the server, with a longer one, which git
                    // prefers, for each path of a header.
                    new.push(entry.clone());
                    for path in &paths {
                        let start = format!("{path}/");
                        let Some(rest) = start.strip_prefix(base.path.as_str()) else {
                            continue;
                        };
                        let mut long = value.clone();
                        long.extend_from_slice(rest.as_bytes());
                        // Another rule of the user's that git prefers to this one would lose.
                        let loses = |other: &Entry| {
                            let theirs = other.value.as_deref().unwrap_or_default();
                            other != entry
                                && is_rewrite(other)
                                && other.key == entry.key
                                && theirs.len() >= value.len()
                                && long.starts_with(theirs)
                        };
                        if every().any(loses) {
                            return None;
                        }
                        new.push(rewrite(number, &start, &entry.key, long));
                    }
                    if new.len() == 1 {
                        continue;
                    }
                }
                if new.iter().any(Entry::is_secret) {
                    return None;
                }
                replaced.insert(index, new);
                routes.push(Route {
                    origin: base.origin,
                    prefix: login.as_ref().map_or_else(String::new, |_| base.path),
                    login,
                    headers: headers.clone(),
                });
            } else if entry.key == "proxy"
                && matches!(entry.section.as_str(), "http" | "remote")
                && entry.is_secret()
            {
                let proxy = Proxy::parse(&value_of(entry))?;
                let mut new = Entry {
                    value: None,
                    ..entry.clone()
                };
                if new.is_secret() {
                    return None;
                }
                let number = shared.proxies.len() + proxies.len();
                let url = format!("http://p{number}:{}@{}", shared.token, shared.address);
                new.value = Some(url.into_bytes());
                replaced.insert(index, vec![new]);
                proxies.push(proxy);
            }
        }

        let elsewhere: Vec<&Entry> = others.iter().copied().chain(repo).collect();
        for origin in &origins {
            let helper = every().any(|entry| is_helper(entry, origin));
            if !can_serve(&headers, origin, helper) {
                return None;
            }
            let paths = header_paths(&headers, origin);
            // With the slash, so `https://host/team-b` is not taken for `https://host/team`.
            let starts: Vec<String> = paths
                .iter()
                .map(|path| format!("{origin}{path}/"))
                .collect();
            let leads_here = |entry: &Entry| {
                let base = entry.sub.as_deref().and_then(Url::parse);
                is_rewrite(entry) && base.is_some_and(|base| base.origin == **origin)
            };
            // Git applies one rewrite, the longest: a rule of the user's for the same URLs would
            // win over the gate's, or lose to it.
            let takes_over = |entry: &Entry| {
                let value = value_of(entry);
                is_rewrite(entry) && starts.iter().any(|start| start.starts_with(&value))
            };
            if every().any(takes_over) || elsewhere.iter().any(|entry| leads_here(entry)) {
                return None;
            }
            let first = headers.iter().find(|rule| {
                rule.value.is_some() && rule.scope.as_ref().is_some_and(|s| s.origin == **origin)
            })?;
            let number = shared.routes.len() + routes.len();
            let mut new: Vec<Entry> = Vec::new();
            for (start, path) in starts.iter().zip(&paths) {
                let (path, start) = (format!("{path}/"), start.clone().into_bytes());
                new.push(rewrite(number, &path, "insteadof", start));
            }
            for (start, path) in named_urls(&headers, origin, entries, &elsewhere)? {
                new.push(rewrite(number, &path, "insteadof", start.into_bytes()));
            }
            // Some hosts take a token as the user name.
            if new.iter().any(Entry::is_secret) {
                return None;
            }
            replaced.entry(first.index).or_default().extend(new);
            routes.push(Route {
                origin: (*origin).to_owned(),
                prefix: String::new(),
                login: None,
                headers: headers.clone(),
            });
        }

        let all_replaced = entries
            .iter()
            .enumerate()
            .all(|(index, entry)| !needed(entry) || replaced.contains_key(&index));
        let basic = |entry: &Entry| {
            entry.key != "proxyauthmethod"
                || ["anyauth", "basic"].contains(&value_of(entry).to_lowercase().as_str())
        };
        if !all_replaced
            || (!routes.is_empty() && (!plain || elsewhere.iter().any(|entry| is_header(entry))))
            || (!proxies.is_empty() && !every().all(basic))
        {
            return None;
        }
        if !routes.is_empty() {
            // The gate's login, in a header so git never prints it with the URL, and no proxy.
            let setting = |key: &str, value: String| Entry {
                section: "http".to_owned(),
                sub: Some(format!("http://{}/", shared.address).into_bytes()),
                key: key.to_owned(),
                value: Some(value.into_bytes()),
            };
            let login = format!("Authorization: Bearer {}", shared.token);
            replaced.values_mut().next()?.extend([
                setting("extraheader", login),
                setting("proxy", String::new()),
            ]);
        }
        self.shared.routes.extend(routes);
        self.shared.proxies.extend(proxies);
        Some(replaced)
    }

    /// Answers requests until every copy of the returned pipe end is closed.
    pub(super) fn start(self) -> io::Result<io::PipeWriter> {
        let Self {
            listener, shared, ..
        } = self;
        let (mut job, alive) = io::pipe()?;
        let over = Arc::new(AtomicBool::new(false));
        let address = shared.address;
        let ended = Arc::clone(&over);
        thread::Builder::new().spawn(move || {
            loop {
                match job.read(&mut [0; 64]) {
                    Ok(0) => break,
                    Err(error) if error.kind() != io::ErrorKind::Interrupted => break,
                    _ => {}
                }
            }
            ended.store(true, Ordering::SeqCst);
            // Wakes the listener, which then closes.
            let _ = TcpStream::connect(address);
        })?;
        let shared = Arc::new(shared);
        let open = Arc::new(AtomicUsize::new(0));
        thread::Builder::new().spawn(move || {
            for stream in listener.incoming() {
                if over.load(Ordering::SeqCst) {
                    break;
                }
                let Ok(stream) = stream else {
                    thread::sleep(Duration::from_millis(50));
                    continue;
                };
                if open.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
                    open.fetch_sub(1, Ordering::SeqCst);
                    continue;
                }
                let (shared, count) = (Arc::clone(&shared), Arc::clone(&open));
                let started = thread::Builder::new().spawn(move || {
                    let _ = shared.serve(&stream);
                    let _ = stream.shutdown(Shutdown::Both);
                    count.fetch_sub(1, Ordering::SeqCst);
                });
                if started.is_err() {
                    open.fetch_sub(1, Ordering::SeqCst);
                }
            }
        })?;
        Ok(alive)
    }
}

/// A request or an answer up to its body, header names in lower case.
struct Head {
    first: String,
    headers: Vec<(String, String)>,
}

impl Head {
    fn read(input: &mut impl BufRead) -> Option<Self> {
        let mut input = input.take(MAX_HEAD);
        let mut lines = Vec::new();
        loop {
            let mut line = Vec::new();
            input.read_until(b'\n', &mut line).ok()?;
            if line.pop() != Some(b'\n') {
                return None;
            }
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            if line.is_empty() {
                break;
            }
            lines.push(String::from_utf8_lossy(&line).into_owned());
        }
        let mut lines = lines.into_iter();
        let first = lines.next()?;
        let headers = lines
            .map(|line| {
                let (name, value) = line.split_once(':')?;
                Some((name.to_ascii_lowercase(), value.trim().to_owned()))
            })
            .collect::<Option<_>>()?;
        Some(Self { first, headers })
    }

    fn all<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.headers
            .iter()
            .filter(move |(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn get(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    fn status(&self) -> Option<u16> {
        self.first.split(' ').nth(1)?.parse().ok()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Body {
    Sized(u64),
    Chunked,
}

impl Body {
    /// `None` when the request doesn't say clearly where its body ends.
    fn of(head: &Head) -> Option<Self> {
        let sizes: Vec<_> = head.all("content-length").collect();
        let codings: Vec<_> = head.all("transfer-encoding").collect();
        match (sizes.as_slice(), codings.as_slice()) {
            ([], []) => Some(Self::Sized(0)),
            ([size], []) => size.parse().ok().map(Self::Sized),
            ([], [coding]) if coding.eq_ignore_ascii_case("chunked") => Some(Self::Chunked),
            _ => None,
        }
    }

    fn copy(self, input: &mut impl BufRead, output: &mut impl Write) -> io::Result<()> {
        let mut part = |input: &mut dyn BufRead, size: u64| -> io::Result<()> {
            if io::copy(&mut input.take(size), output)? == size {
                Ok(())
            } else {
                Err(io::ErrorKind::UnexpectedEof.into())
            }
        };
        if let Self::Sized(size) = self {
            return part(input, size);
        }
        loop {
            let mut line = String::new();
            input.by_ref().take(256).read_line(&mut line)?;
            let digits = line.split(';').next().unwrap_or_default().trim();
            let size = u64::from_str_radix(digits, 16)
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
            if size > 0 {
                part(input, size)?;
            }
            let mut end = [0; 2];
            input.read_exact(&mut end)?;
            // A trailer after the last chunk is refused with the rest.
            if end != *b"\r\n" {
                return Err(io::ErrorKind::InvalidData.into());
            }
            if size == 0 {
                return Ok(());
            }
        }
    }
}

/// A request the gate passes on.
struct Request<'a> {
    number: usize,
    route: &'a Route,
    path: &'a str,
    repo: &'a str,
    service: &'static str,
    post: bool,
}

impl Request<'_> {
    /// What git expects back. Anything else, such as a page for a browser, is not passed on.
    fn answer_type(&self) -> String {
        let kind = if self.post { "result" } else { "advertisement" };
        format!("application/x-{}-{kind}", self.service)
    }

    /// curl's options, the secret among them. They go through a pipe: arguments and environment
    /// variables show to other processes.
    fn curl_options(&self, head: &Head, body: Body) -> String {
        let mut options = String::from(
            "silent\ninclude\nno-buffer\ngloboff\npath-as-is\nhttp1.1\nsuppress-connect-headers\n",
        );
        let mut set = |name: &str, value: &str| {
            options.push_str(name);
            options.push_str(" = \"");
            for c in value.chars() {
                if matches!(c, '\\' | '"') {
                    options.push('\\');
                }
                options.push(c);
            }
            options.push_str("\"\n");
        };
        set("proto", "=https");
        set("connect-timeout", "60");
        let query = if self.post {
            String::new()
        } else {
            format!("?service={}", self.service)
        };
        set("url", &format!("{}{}{query}", self.route.origin, self.path));
        if self.post {
            set("request", "POST");
            match body {
                Body::Sized(size) if size <= MAX_WHOLE_BODY => set("data-binary", "@-"),
                _ => set("upload-file", "-"),
            }
            set(
                "header",
                &format!("Content-Type: application/x-{}-request", self.service),
            );
            set("header", "Expect:");
            if head.get("content-encoding") == Some("gzip") {
                set("header", "Content-Encoding: gzip");
            }
        }
        set("header", &format!("Accept: {}", self.answer_type()));
        if head
            .get("accept-encoding")
            .is_some_and(|value| value.contains("gzip"))
        {
            set("header", "Accept-Encoding: gzip");
        }
        for (name, key) in [
            ("Git-Protocol", "git-protocol"),
            ("User-Agent", "user-agent"),
        ] {
            let plain = |b: u8| b.is_ascii_graphic() || b == b' ';
            if let Some(value) = head
                .get(key)
                .filter(|value| !value.is_empty() && value.bytes().all(plain))
            {
                set("header", &format!("{name}: {value}"));
            }
        }
        if let Some((user, password)) = &self.route.login {
            set("user", &format!("{user}:{password}"));
        }
        for header in headers_for(&self.route.headers, &self.route.origin, self.repo) {
            set("header", header);
        }
        options
    }
}

impl Shared {
    fn serve(&self, stream: &TcpStream) -> io::Result<()> {
        stream.set_read_timeout(Some(HEAD_TIMEOUT))?;
        let mut input = BufReader::new(stream.try_clone()?);
        let Some(head) = Head::read(&mut input) else {
            return Ok(());
        };
        stream.set_read_timeout(None)?;
        let mut words = head.first.split(' ');
        let (method, target) = (
            words.next().unwrap_or_default(),
            words.next().unwrap_or_default(),
        );
        if method == "CONNECT" {
            return self.tunnel(stream, input, &head, target);
        }
        let login = format!("Bearer {}", self.token);
        let known = head.all("authorization").any(|value| same(value, &login));
        let request = known.then(|| self.admit(method, target)).flatten();
        match (request, Body::of(&head)) {
            (Some(request), Some(body)) => self.fetch(stream, input, &head, &request, body),
            _ => refuse(stream, 403, ""),
        }
    }

    /// The request for `target`, when it is one of git's within a route's scope.
    fn admit<'a>(&'a self, method: &str, target: &'a str) -> Option<Request<'a>> {
        let (path, query) = match target.split_once('?') {
            Some((path, query)) => (path, Some(query)),
            None => (target, None),
        };
        let rest = path.strip_prefix('/')?;
        let (number, _) = rest.split_once('/')?;
        let path = &rest[number.len()..];
        let number: usize = number.parse().ok()?;
        let route = self.routes.get(number)?;
        let (service, repo) = [UPLOAD, RECEIVE].into_iter().find_map(|service| {
            let repo = match (method, query) {
                ("GET", Some(query)) if query.strip_prefix("service=") == Some(service) => {
                    path.strip_suffix("/info/refs")
                }
                ("POST", None) => path.strip_suffix(service)?.strip_suffix('/'),
                _ => None,
            };
            Some((service, repo?))
        })?;
        let allowed = service == UPLOAD || self.push;
        (allowed && !repo.is_empty() && is_safe_path(path) && path.starts_with(&route.prefix))
            .then_some(Request {
                number,
                route,
                path,
                repo,
                service,
                post: method == "POST",
            })
    }

    fn fetch(
        &self,
        mut client: &TcpStream,
        mut input: BufReader<TcpStream>,
        head: &Head,
        request: &Request<'_>,
        body: Body,
    ) -> io::Result<()> {
        let mut cmd = programs::command("curl");
        // First, so curl doesn't read the user's own `.curlrc`.
        cmd.arg("--disable")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let mut options = super::linux::piped_option(&mut cmd, "--config")?;
        let child = cmd.spawn();
        // Only curl keeps the reading end now, so a curl that dies can't block the write.
        drop(cmd);
        let Ok(mut child) = child else {
            return refuse(client, 502, "");
        };
        let (stdin, stdout) = (child.stdin.take(), child.stdout.take());
        let child = Arc::new(Mutex::new(child));
        let _reaped = Reaped(Arc::clone(&child));
        let (Some(mut stdin), Some(stdout)) = (stdin, stdout) else {
            return refuse(client, 502, "");
        };
        let written = options.write_all(request.curl_options(head, body).as_bytes());
        drop(options);
        if written.is_err() {
            return refuse(client, 502, "");
        }
        let curl = Arc::clone(&child);
        thread::Builder::new().spawn(move || {
            if body.copy(&mut input, &mut stdin).is_ok() {
                drop(stdin);
                // Until git goes away: the download is then of no use.
                while matches!(input.read(&mut [0; 256]), Ok(size) if size > 0) {}
            }
            // Before a half-sent body is closed, which curl would take for its end.
            stop(&curl);
        })?;

        let mut stdout = BufReader::new(stdout);
        let answer = loop {
            match Head::read(&mut stdout) {
                Some(head) if matches!(head.status(), Some(100..=199)) => {}
                head => break head,
            }
        };
        let Some((status, answer)) = answer.and_then(|head| Some((head.status()?, head))) else {
            return refuse(client, 502, "");
        };
        if !request.post && matches!(status, 301 | 302 | 303 | 307 | 308) {
            return match answer
                .get("location")
                .and_then(|to| self.relocate(request, to))
            {
                Some(to) => refuse(client, status, &format!("Location: {to}\r\n")),
                None => refuse(client, 502, ""),
            };
        }
        let kind = request.answer_type();
        let same_kind = answer.get("content-type").is_some_and(|value| {
            let value = value.split(';').next().unwrap_or_default();
            value.trim().eq_ignore_ascii_case(&kind)
        });
        let encoding = match answer.get("content-encoding") {
            None | Some("identity") => Some(""),
            Some("gzip") => Some("Content-Encoding: gzip\r\n"),
            Some(_) => None,
        };
        let encoding = match (status, encoding) {
            (200, Some(encoding)) if same_kind => encoding,
            // Git would ask for a login for the gate itself.
            (401 | 407, _) => return refuse(client, 403, ""),
            (400..=599, _) => return refuse(client, status, ""),
            _ => return refuse(client, 502, ""),
        };
        write!(
            client,
            "HTTP/1.1 200 OK\r\nConnection: close\r\nCache-Control: no-cache\r\n\
             Content-Type: {kind}\r\n{encoding}Transfer-Encoding: chunked\r\n\r\n"
        )?;
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let size = stdout.read(&mut buffer)?;
            if size == 0 {
                break;
            }
            write!(client, "{size:x}\r\n")?;
            client.write_all(&buffer[..size])?;
            client.write_all(b"\r\n")?;
        }
        // Without its last chunk git sees that the answer was cut short.
        let done = child
            .lock()
            .is_ok_and(|mut child| child.wait().is_ok_and(|status| status.success()));
        if done {
            client.write_all(b"0\r\n\r\n")?;
        }
        Ok(())
    }

    /// Where git should go for the redirect `to`: back through the gate for the same server, which
    /// checks the scope again, else straight there, without what the gate adds.
    fn relocate(&self, request: &Request<'_>, to: &str) -> Option<String> {
        let (base, query) = to.split_once('?')?;
        if query != format!("service={}", request.service) {
            return None;
        }
        let url = if base.starts_with('/') && !base.starts_with("//") {
            Url::parse(format!("{}{base}", request.route.origin).as_bytes())?
        } else {
            Url::parse(base.as_bytes())?
        };
        if url.user.is_some() {
            return None;
        }
        Some(if url.origin == request.route.origin {
            let number = request.number;
            format!("http://{}/{number}{}?{query}", self.address, url.path)
        } else {
            format!("{}{}?{query}", url.origin, url.path)
        })
    }

    /// Opens a tunnel through the proxy the login names. Git encrypts what passes in it, and the
    /// proxy's own answer, which could repeat the login, is not passed on. Without `CONNECT` it
    /// would be the target that answers, so a plain `http` URL is refused.
    fn tunnel(
        &self,
        mut client: &TcpStream,
        mut input: BufReader<TcpStream>,
        head: &Head,
        target: &str,
    ) -> io::Result<()> {
        let proxy = self.proxies.iter().enumerate().find(|(number, _)| {
            let login = base64(format!("p{number}:{}", self.token).as_bytes());
            head.all("proxy-authorization")
                .any(|value| same(value, &format!("Basic {login}")))
        });
        let Some((_, proxy)) = proxy else {
            // curl asks without the login first, to learn what the proxy takes.
            return refuse(
                client,
                407,
                "Proxy-Authenticate: Basic realm=\"roomia\"\r\n",
            );
        };
        let plain = |b: u8| b.is_ascii_alphanumeric() || b".-:[]".contains(&b);
        if !target.contains(':') || !target.bytes().all(plain) {
            return refuse(client, 400, "");
        }
        let Some(mut server) = connect(proxy) else {
            return refuse(client, 502, "");
        };
        write!(
            server,
            "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Authorization: Basic {}\r\n\r\n",
            proxy.login
        )?;
        // A proxy that never answers would hold this thread and both sockets.
        server.set_read_timeout(Some(self.proxy_timeout))?;
        let mut answer = BufReader::new(server.try_clone()?);
        let opened = Head::read(&mut answer).and_then(|head| head.status());
        if !matches!(opened, Some(200..=299)) {
            return refuse(client, 502, "");
        }
        // An open tunnel may be silent for as long as the server works.
        server.set_read_timeout(None)?;
        client.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")?;
        thread::Builder::new().spawn(move || {
            let _ = io::copy(&mut input, &mut server);
            let _ = server.shutdown(Shutdown::Both);
        })?;
        io::copy(&mut answer, &mut client)?;
        Ok(())
    }
}

/// Stops curl and collects it, however the request ends.
struct Reaped(Arc<Mutex<Child>>);

impl Drop for Reaped {
    fn drop(&mut self) {
        stop(&self.0);
        if let Ok(mut child) = self.0.lock() {
            let _ = child.wait();
        }
    }
}

fn stop(child: &Mutex<Child>) {
    if let Ok(mut child) = child.lock() {
        let _ = child.kill();
    }
}

fn connect(proxy: &Proxy) -> Option<TcpStream> {
    (proxy.host.as_str(), proxy.port)
        .to_socket_addrs()
        .ok()?
        .find_map(|address| TcpStream::connect_timeout(&address, HEAD_TIMEOUT).ok())
}

/// Compares in a time that doesn't tell where the two differ.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0u8, |diff, (a, b)| diff | (a ^ b))
            == 0
}

/// Answers without a body, with `headers` as whole lines.
fn refuse(mut client: &TcpStream, status: u16, headers: &str) -> io::Result<()> {
    write!(
        client,
        "HTTP/1.1 {status} roomia\r\nConnection: close\r\nContent-Length: 0\r\n{headers}\r\n"
    )
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use anyhow::{Context, Result};

    use super::{super::git_config, *};

    fn entries(text: &str) -> Vec<Entry> {
        git_config::parse(text.as_bytes()).unwrap().entries
    }

    /// The gate for config files with these texts (every secret in them is made up), and whether
    /// it serves each.
    fn plan(push: bool, texts: &[&str]) -> (Gate, Vec<Replaced>) {
        plan_in("", push, texts)
    }

    /// As [`plan`], in a workspace whose own config is `repo`.
    fn plan_in(repo: &str, push: bool, texts: &[&str]) -> (Gate, Vec<Replaced>) {
        let files: Vec<_> = texts.iter().map(|text| entries(text)).collect();
        let files: Vec<&[Entry]> = files.iter().map(Vec::as_slice).collect();
        let mut gate = Gate::open(push, true).unwrap();
        gate.curl = true;
        let plans = gate.plan(&files, &entries(repo));
        (gate, plans)
    }

    /// The URLs a file's plan sends to the gate.
    fn rewritten(plan: &Replaced) -> Vec<String> {
        let new = plan.values().flatten();
        new.filter(|entry| is_rewrite(entry))
            .map(value_of)
            .collect()
    }

    fn served(texts: &[&str]) -> Vec<bool> {
        let (_, plans) = plan(true, texts);
        plans.iter().map(|plan| !plan.is_empty()).collect()
    }

    /// curl's options for a fetch of `target` through `gate`, when it lets it pass.
    fn options(gate: &Gate, target: &str) -> Option<String> {
        let head = Head {
            first: String::new(),
            headers: Vec::new(),
        };
        let target = format!("{target}/info/refs?service=git-upload-pack");
        let request = gate.shared.admit("GET", &target)?;
        Some(request.curl_options(&head, Body::Sized(0)))
    }

    const TEAM: &str =
        "[http \"https://Git.example.invalid:443/team\"]\nextraHeader = \"X-Token: FAKE\"\n";

    #[test]
    fn a_header_goes_only_to_its_own_host_and_path() {
        let (gate, plans) = plan(true, &[TEAM]);
        let new = &plans[0][&0];
        let base = format!("http://{}/", gate.shared.address);
        assert_eq!(new[0].sub, Some(format!("{base}0/team/").into_bytes()));
        assert_eq!(value_of(&new[0]), "https://git.example.invalid/team/");
        assert_eq!(new[1].sub, Some(base.into_bytes()));
        assert!(new.iter().all(|entry| !value_of(entry).contains("FAKE")));

        for (path, added) in [
            ("/team/a.git", true),
            ("/team", true),
            ("/teamwork/a.git", false),
            ("/Team/a.git", false),
            ("/other/team/a.git", false),
        ] {
            let options = options(&gate, &format!("/0{path}")).unwrap();
            assert_eq!(options.contains("X-Token: FAKE"), added, "{path}");
            let url = format!("url = \"https://git.example.invalid{path}/info/refs?");
            assert!(options.contains(&url), "{options}");
            assert!(!options.contains("location"), "{options}");
        }
        for path in [
            "/0/team/../other/a",
            "/0/team/%2e%2E/other",
            "/0/team/..%2fother",
            "/0/team/a\\b",
            "/0.evil.invalid/team/a",
            "/1/team/a",
            "/team/a",
            "",
        ] {
            assert!(options(&gate, path).is_none(), "{path}");
        }
    }

    #[test]
    fn headers_follow_gits_order_and_the_longest_path() {
        let text = "[http \"https://h.invalid\"]\nextraHeader = A: 1\n\
                    [http \"https://h.invalid/x/\"]\nextraHeader = B: 2\n\
                    [http \"https://h.invalid\"]\nextraHeader = C: 3\n\
                    [http \"https://h.invalid/y\"]\nextraHeader =\nextraHeader = D: 4\n\
                    [http \"https://other.invalid\"]\nextraHeader = E: 5\n";
        let rules = header_rules(&entries(text)).unwrap();
        let headers = |repo| headers_for(&rules, "https://h.invalid", repo);
        assert_eq!(headers("/x/a"), ["A: 1", "B: 2"]);
        assert_eq!(headers("/y"), ["D: 4"]);
        assert_eq!(headers("/z"), ["A: 1", "C: 3"]);
        assert!(headers_for(&rules, "https://h.invalid:8443", "/x/a").is_empty());
    }

    #[test]
    fn a_login_goes_only_below_its_own_base() {
        let text = "[url \"https://ada:FAKE%21@h.invalid/team/\"]\n\
                    insteadOf = \"ex:\"\npushInsteadOf = https://h.invalid/team/\n";
        let (gate, plans) = plan(true, &[text]);
        let new = &plans[0][&0][0];
        let base = format!("http://{}/0/team/", gate.shared.address);
        assert_eq!(new.sub, Some(base.into_bytes()));
        assert_eq!(
            (new.key.as_str(), value_of(new).as_str()),
            ("insteadof", "ex:")
        );
        assert_eq!(plans[0][&1][0].key, "pushinsteadof");
        let sent = options(&gate, "/0/team/a").unwrap();
        assert!(sent.contains("\nuser = \"ada:FAKE!\"\n"), "{sent}");
        assert!(options(&gate, "/0/other/a").is_none());
    }

    #[test]
    fn a_users_rewrite_to_a_served_host_goes_through_the_gate() {
        let text = format!("{TEAM}[url \"https://git.example.invalid/\"]\ninsteadOf = \"ex:\"\n");
        let (gate, plans) = plan(true, &[&text]);
        // Only below the header's path: the user's own rule stays for the rest of the host.
        let new = &plans[0][&1];
        assert_eq!(new.len(), 2);
        assert_eq!(new[0], entries(&text)[1]);
        let base = format!("http://{}/0/team/", gate.shared.address);
        assert_eq!(new[1].sub, Some(base.into_bytes()));
        assert_eq!(value_of(&new[1]), "ex:team/");
        assert!(options(&gate, "/0/team/a").unwrap().contains("FAKE"));

        // A rule for another place on the host is not the gate's.
        let text = format!("{TEAM}[url \"https://git.example.invalid/b/\"]\ninsteadOf = \"ex:\"\n");
        let (_, plans) = plan(true, &[&text]);
        assert!(plans[0].contains_key(&0) && !plans[0].contains_key(&1));
        // One below the path is, whole.
        let text =
            format!("{TEAM}[url \"https://git.example.invalid/team/b/\"]\ninsteadOf = \"ex:\"\n");
        let (_, plans) = plan(true, &[&text]);
        assert_eq!(plans[0][&1].len(), 1);
        assert_eq!(value_of(&plans[0][&1][0]), "ex:");
        // Git prefers the second of these for `ex:team/a`, and must still do so.
        let text = format!(
            "{TEAM}[url \"https://git.example.invalid/\"]\ninsteadOf = \"ex:\"\n\
             [url \"https://other.invalid/\"]\ninsteadOf = \"ex:te\"\n"
        );
        assert_eq!(served(&[&text]), [false]);
    }

    #[test]
    fn the_repositorys_own_settings_count() {
        for repo in [
            "[http]\nsslCAInfo = /ca.pem",
            "[http]\nsslCert = /client.pem",
            "[http \"https://git.example.invalid\"]\nproxy = proxy.invalid:8080",
            "[http \"https://git.example.invalid/team/\"]\nextraHeader = Y: FAKE",
            "[lfs]\nrepositoryFormatVersion = 0",
            "[filter \"lfs\"]\nprocess = git-lfs filter-process",
        ] {
            let (gate, plans) = plan_in(repo, true, &[TEAM]);
            assert!(plans[0].is_empty() && gate.is_empty(), "{repo}");
        }
        let repo = "[core]\nbare = false\n[http]\npostBuffer = 1048576\n\
                    [remote \"o\"]\nurl = https://git.example.invalid/team/a.git\n";
        let (_, plans) = plan_in(repo, true, &[TEAM]);
        assert_eq!(rewritten(&plans[0]), ["https://git.example.invalid/team/"]);

        // For a proxy only how git logs in to it counts.
        let proxy = "[http]\nproxy = ada:FAKE@proxy.invalid:8080\n";
        let (_, plans) = plan_in("[http]\nproxyAuthMethod = ntlm", true, &[proxy]);
        assert!(plans[0].is_empty());
        let (_, plans) = plan_in("[http]\nsslCAInfo = /ca.pem", true, &[proxy]);
        assert!(!plans[0].is_empty());
    }

    #[test]
    fn other_repositories_on_the_host_keep_their_credential_helper() {
        const HOST: &str = "https://git.example.invalid/";
        let login = "[http \"https://git.example.invalid/team\"]\n\
                     extraHeader = \"Authorization: Basic FAKE\"\n";
        let helper = "[credential]\nhelper = cache\n";
        let (_, plans) = plan(true, &[&format!("{login}{helper}")]);
        let urls = rewritten(&plans[0]);
        assert_eq!(urls, [format!("{HOST}team/")]);
        for path in ["other/a", "teamwork/a", "team-b/a", "team.git"] {
            let url = format!("{HOST}{path}");
            assert!(!urls.iter().any(|start| url.starts_with(start)), "{url}");
        }

        // With another header git still asks the helper, for the header's own path too.
        for helper in [
            helper,
            "[credential \"https://git.example.invalid\"]\nhelper = store\n",
            "[credential \"https://*.example.invalid\"]\nhelper = store\n",
        ] {
            assert_eq!(served(&[&format!("{TEAM}{helper}")]), [false], "{helper}");
            assert_eq!(served(&[TEAM, helper]), [false, false], "{helper}");
            let (_, plans) = plan_in(helper, true, &[TEAM]);
            assert!(plans[0].is_empty(), "{helper}");
        }
        for helper in [
            "[credential]\nhelper =\n",
            "[credential \"https://other.invalid\"]\nhelper = store\n",
        ] {
            assert_eq!(served(&[&format!("{TEAM}{helper}")]), [true], "{helper}");
        }

        // A header for one repository, and one that a later rule drops.
        for more in [
            "[http \"https://h.invalid/a.git\"]\nextraHeader = X: FAKE\n",
            "[http \"https://h.invalid\"]\nextraHeader = X: FAKE\n\
             [http \"https://h.invalid/a\"]\nextraHeader =\n",
        ] {
            assert_eq!(served(&[more]), [false], "{more}");
        }
        let both = "[http \"https://h.invalid/a\"]\nextraHeader = X: FAKE\n\
                    [http \"https://h.invalid/a/b.git\"]\nextraHeader = Y: FAKE\n";
        assert_eq!(served(&[both]), [true]);
    }

    #[test]
    fn a_url_with_a_user_name_goes_through_the_gate_too() {
        const PLAIN: &str = "https://git.example.invalid/team/";
        let repo = "[remote \"o\"]\nurl = https://Org@Git.example.invalid:443/team/a.git\n";
        let (gate, plans) = plan_in(repo, true, &[TEAM]);
        // As the remote writes it, and only where the header applies.
        let named = "https://Org@Git.example.invalid:443/team/";
        assert_eq!(rewritten(&plans[0]), [PLAIN, named]);
        let base = format!("http://{}/0/team/", gate.shared.address);
        assert_eq!(plans[0][&0][1].sub, Some(base.into_bytes()));
        let sent = options(&gate, "/0/team/a.git").unwrap();
        assert!(sent.contains("X-Token: FAKE"), "{sent}");
        assert!(!sent.contains("Org"), "{sent}");

        // A name in the user's own files, the one with the header or another.
        let ada = "[remote \"o\"]\npushurl = https://ada@git.example.invalid/team/b\n";
        let named = "https://ada@git.example.invalid/team/";
        let (_, plans) = plan(true, &[&format!("{TEAM}{ada}")]);
        assert_eq!(rewritten(&plans[0]), [PLAIN, named]);
        let (_, plans) = plan(true, &[TEAM, ada]);
        assert_eq!(rewritten(&plans[0]), [PLAIN, named]);

        // The host in capitals, without a name.
        let repo = "[remote \"o\"]\nurl = https://Git.example.invalid/team/a.git\n";
        let (_, plans) = plan_in(repo, true, &[TEAM]);
        let expected = [PLAIN, "https://Git.example.invalid/team/"];
        assert_eq!(rewritten(&plans[0]), expected);

        // A header for the whole host.
        let whole = "[http \"https://h.invalid\"]\nextraHeader = X: FAKE\n";
        let repo = "[remote \"o\"]\nurl = https://ada@h.invalid/a\n";
        let (_, plans) = plan_in(repo, true, &[whole]);
        let expected = ["https://h.invalid/", "https://ada@h.invalid/"];
        assert_eq!(rewritten(&plans[0]), expected);

        // The user's own rule for the name stays, with one for the header's path.
        let rule = "[url \"https://git.example.invalid/\"]\n\
                    insteadOf = https://ada@git.example.invalid/\n";
        let (_, plans) = plan_in(ada, true, &[&format!("{TEAM}{rule}")]);
        let expected = [PLAIN, "https://ada@git.example.invalid/", named];
        assert_eq!(rewritten(&plans[0]), expected);

        // Another host's name is no concern of the gate's.
        let repo = "[remote \"o\"]\nurl = https://ada@other.invalid/team/a\n";
        let (_, plans) = plan_in(repo, true, &[TEAM]);
        assert_eq!(rewritten(&plans[0]), [PLAIN]);
    }

    #[test]
    fn a_url_with_a_password_is_never_rewritten_or_stored() {
        let remote = |url: &str| format!("[remote \"o\"]\nurl = {url}\n");
        // It needs the header as well, so the file stays as it was.
        let repo = remote("https://ada:PASS@git.example.invalid/team/a");
        let (gate, plans) = plan_in(&repo, true, &[TEAM]);
        assert!(plans[0].is_empty() && gate.is_empty());
        // Without a header git reaches it as before.
        let repo = remote("https://ada:PASS@git.example.invalid/other/a");
        let (gate, plans) = plan_in(&repo, true, &[TEAM]);
        assert_eq!(rewritten(&plans[0]), ["https://git.example.invalid/team/"]);
        let mut texts = vec![
            format!("{:?}", gate.shared.routes),
            options(&gate, "/0/team/a").unwrap(),
        ];
        for entry in plans[0].values().flatten() {
            let sub = entry.sub.as_deref().unwrap_or_default();
            texts.push(String::from_utf8_lossy(sub).into_owned());
            texts.push(value_of(entry));
        }
        for text in texts {
            assert!(!text.contains("PASS") && !text.contains("ada"), "{text}");
        }
    }

    #[test]
    fn a_remote_the_gate_would_break_leaves_the_file_as_it_is() {
        for repo in [
            // A token as the user name.
            "[remote \"o\"]\nurl = https://FAKE0123456789abcdef@git.example.invalid/team/a",
            // A rewrite for it would also catch `/team-b`, which has no header.
            "[remote \"o\"]\nurl = https://ada@git.example.invalid/team",
            "[remote \"o\"]\nurl = https://git.example.invalid/team",
            "[remote \"o\"]\nurl = https://ada@git.example.invalid/team/../a",
            // Git applies one rewrite, so what this one makes would miss the gate.
            "[url \"https://ada@git.example.invalid/\"]\ninsteadOf = \"ex:\"",
        ] {
            let (gate, plans) = plan_in(repo, true, &[TEAM]);
            assert!(plans[0].is_empty() && gate.is_empty(), "{repo}");
        }
        // Outside the header's path git asks for this login itself, so it doesn't go to the gate.
        let repo = "[remote \"o\"]\nurl = https://ada@git.example.invalid/teamwork/a";
        let (_, plans) = plan_in(repo, true, &[TEAM]);
        let urls = rewritten(&plans[0]);
        let remote = "https://ada@git.example.invalid/teamwork/a";
        assert!(!urls.is_empty() && !urls.iter().any(|url| remote.starts_with(url)));
    }

    #[test]
    fn what_the_gate_cannot_add_safely_is_left_as_it_is() {
        for text in [
            // For every server, one of the agent's own included.
            "[http]\nextraHeader = X: FAKE",
            // Not encrypted, a pattern, or only for one user name.
            "[http \"http://h.invalid\"]\nextraHeader = X: FAKE",
            "[http \"https://*.h.invalid\"]\nextraHeader = X: FAKE",
            "[http \"https://ada@h.invalid\"]\nextraHeader = X: FAKE",
            // Headers that could send the request elsewhere, or that curl reads from a file.
            "[http \"https://h.invalid\"]\nextraHeader = \"Host: FAKE\"",
            "[http \"https://h.invalid\"]\nextraHeader = \"X: FAKE\\nHost: a\"",
            "[http \"https://h.invalid\"]\nextraHeader = @/FAKE",
            "[url \"http://a:FAKE@h.invalid/\"]\ninsteadOf = x:",
            "[credential]\nhelper = \"!f() { echo password=FAKE; }; f\"",
            "[remote \"o\"]\nurl = https://a:FAKE@h.invalid/a",
            "[http]\nproxy = socks5://a:FAKE@proxy.invalid",
            "[http]\nproxy = https://a:FAKE@proxy.invalid",
            "[http]\nproxy = a:FAKE@proxy.invalid\nproxyAuthMethod = ntlm",
        ] {
            assert_eq!(served(&[text]), [false], "{text}");
        }
        // Settings the gate's own requests would not follow.
        for more in [
            "[http]\nsslCAInfo = /ca.pem",
            "[http]\nproxy = proxy.invalid:8080",
            "[filter \"lfs\"]\nprocess = git-lfs filter-process",
            "[protocol]\nallow = never",
            "[url \"git@git.example.invalid:\"]\ninsteadOf = https://git.example.invalid/",
            "[url \"ssh://a.invalid/\"]\ninsteadOf = https://",
        ] {
            assert_eq!(served(&[&format!("{TEAM}{more}")]), [false], "{more}");
            assert_eq!(served(&[TEAM, more]), [false, false], "{more}");
        }
        // A rule in another file, which may not apply where this one does.
        for other in [
            "[http]\nextraHeader =",
            "[url \"https://git.example.invalid/\"]\ninsteadOf = \"ex:\"",
        ] {
            assert_eq!(served(&[TEAM, other]), [false, false], "{other}");
        }
        assert_eq!(served(&[TEAM, "[user]\nname = Ada"]), [true, false]);
        // One secret it can't add keeps the whole file.
        let both = format!("{TEAM}[http]\nextraHeader = X: FAKE");
        assert_eq!(served(&[&both]), [false]);
    }

    #[test]
    fn only_gits_own_requests_pass_and_a_push_only_when_allowed() {
        for push in [true, false] {
            let (gate, _) = plan(push, &[TEAM]);
            let passes = |method, target| gate.shared.admit(method, target).is_some();
            assert!(passes("POST", "/0/team/a/git-upload-pack"));
            assert_eq!(passes("POST", "/0/team/a/git-receive-pack"), push);
            let refs = "/0/team/a/info/refs?service=git-receive-pack";
            assert_eq!(passes("GET", refs), push);
            for (method, target) in [
                ("GET", "/0/team/a/info/refs"),
                ("GET", "/0/team/a/info/refs?service=git-upload-pack&x=1"),
                ("GET", "/0/team/a/HEAD"),
                ("GET", "/0/api/v4/user"),
                ("TRACE", "/0/team/a/git-upload-pack"),
                ("POST", "/0/team/a/git-upload-pack?x"),
                ("POST", "/0/team/a/info/lfs/objects/batch"),
                ("POST", "/0/git-upload-pack"),
            ] {
                assert!(!passes(method, target), "{method} {target}");
            }
        }
    }

    #[test]
    fn a_redirect_keeps_the_secret_on_its_host() {
        let (gate, _) = plan(true, &[TEAM]);
        let target = "/0/team/a/info/refs?service=git-upload-pack";
        let request = gate.shared.admit("GET", target).unwrap();
        let query = "info/refs?service=git-upload-pack";
        let to = |place: &str| gate.shared.relocate(&request, &format!("{place}{query}"));
        let back = format!("http://{}/0/b/{query}", gate.shared.address);
        assert_eq!(to("https://git.example.invalid/b/"), Some(back.clone()));
        assert_eq!(to("/b/"), Some(back));
        let away = "https://evil.invalid/b/";
        assert_eq!(to(away), Some(format!("{away}{query}")));
        for place in [
            "http://git.example.invalid/b/",
            "//evil.invalid/",
            "/b/../",
            "b/",
        ] {
            assert_eq!(to(place), None, "{place}");
        }
    }

    #[test]
    fn a_body_ends_where_the_request_says() {
        let copy = |body: Body, text: &str| {
            let mut out = Vec::new();
            body.copy(&mut text.as_bytes(), &mut out)
                .ok()
                .map(|()| String::from_utf8(out).unwrap())
        };
        assert_eq!(copy(Body::Sized(3), "abcd").as_deref(), Some("abc"));
        assert_eq!(copy(Body::Sized(5), "abcd"), None);
        let chunks = "3\r\nabc\r\n1;x\r\nd\r\n0\r\n\r\nmore";
        assert_eq!(copy(Body::Chunked, chunks).as_deref(), Some("abcd"));
        for text in ["3\r\nab", "x\r\n", "1\r\nab\r\n0\r\n\r\n", ""] {
            assert_eq!(copy(Body::Chunked, text), None, "{text}");
        }
        assert_eq!(base64(b"a:bc"), "YTpiYw==");
        assert_eq!(base64(b"abcde"), "YWJjZGU=");
        assert_eq!(base64(b"abc"), "YWJj");
    }

    /// The whole answer of the gate at `address` to `request`.
    fn ask(address: SocketAddr, request: &str) -> Result<String> {
        let mut stream = TcpStream::connect(address)?;
        stream.set_read_timeout(Some(HEAD_TIMEOUT))?;
        stream.write_all(request.as_bytes())?;
        let mut answer = String::new();
        stream.read_to_string(&mut answer)?;
        Ok(answer)
    }

    #[test]
    fn a_proxy_login_reaches_only_the_proxy_and_the_gate_ends_with_the_job() -> Result<()> {
        // A proxy that answers one request, with the login it got.
        let proxy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = proxy.local_addr()?.port();
        let (sent, got) = mpsc::channel();
        thread::spawn(move || -> io::Result<()> {
            let (mut stream, _) = proxy.accept()?;
            let head = Head::read(&mut BufReader::new(stream.try_clone()?));
            let login = head.and_then(|head| Some(head.get("proxy-authorization")?.to_owned()));
            write!(stream, "HTTP/1.1 200 OK\r\nX-Got: {login:?}\r\n\r\nhello")?;
            let _ = sent.send(login);
            Ok(())
        });

        let home = tempfile::tempdir()?;
        let config = format!("[http]\nproxy = ada:FAKE@127.0.0.1:{port}\n");
        std::fs::write(home.path().join(".gitconfig"), config)?;
        let gated = git_config::to_gate(home.path(), home.path(), None, true, true, |_| true);
        assert!(!gated.urls);
        let alive = gated.alive.context("the gate runs")?;
        let text = String::from_utf8(gated.files[0].text.clone())?;
        assert!(!text.contains("FAKE"), "{text}");
        let url = text.split('"').nth(1).context("the proxy's value")?;
        let (login, address) = url
            .strip_prefix("http://")
            .and_then(|url| url.split_once('@'))
            .context("the gate's address")?;
        let address: SocketAddr = address.parse()?;

        let connect = "CONNECT h.invalid:443 HTTP/1.1\r\n";
        for login in ["", "Proxy-Authorization: Basic cDA6eA==\r\n"] {
            let answer = ask(address, &format!("{connect}{login}\r\n"))?;
            assert!(answer.starts_with("HTTP/1.1 407 "), "{answer}");
        }
        let answer = ask(
            address,
            "GET /0/a/info/refs?service=git-upload-pack HTTP/1.1\r\n\r\n",
        )?;
        assert!(answer.starts_with("HTTP/1.1 403 "), "{answer}");

        let login = base64(login.as_bytes());
        let request = format!("{connect}Proxy-Authorization: Basic {login}\r\n\r\n");
        let answer = ask(address, &request)?;
        assert_eq!(
            answer, "HTTP/1.1 200 Connection established\r\n\r\nhello",
            "the proxy's own headers stay outside"
        );
        let expected = format!("Basic {}", base64(b"ada:FAKE"));
        assert_eq!(got.recv_timeout(HEAD_TIMEOUT)?, Some(expected));

        drop(alive);
        let closed = (0..100).any(|_| {
            thread::sleep(Duration::from_millis(20));
            TcpStream::connect(address).is_err()
        });
        assert!(closed, "the gate outlived the job");
        Ok(())
    }

    #[test]
    fn a_silent_proxy_is_given_up_but_not_a_silent_tunnel() -> Result<()> {
        const WAIT: Duration = Duration::from_secs(1);
        let proxy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = proxy.local_addr()?.port();
        let (sent, got) = mpsc::channel::<bool>();
        thread::spawn(move || -> io::Result<()> {
            // Says nothing, and sees whether the gate hangs up.
            let (mut silent, _) = proxy.accept()?;
            silent.set_read_timeout(Some(HEAD_TIMEOUT))?;
            let _ = sent.send(silent.read_to_end(&mut Vec::new()).is_ok());
            // Answers at once, then says nothing for longer than the gate waits for an answer.
            let (mut slow, _) = proxy.accept()?;
            let _ = Head::read(&mut BufReader::new(slow.try_clone()?));
            slow.write_all(b"HTTP/1.1 200 OK\r\n\r\n")?;
            thread::sleep(WAIT + WAIT / 2);
            slow.write_all(b"hello")
        });

        let config = format!("[http]\nproxy = ada:FAKE@127.0.0.1:{port}\n");
        let (mut gate, _) = plan(true, &[&config]);
        gate.shared.proxy_timeout = WAIT;
        let address = gate.shared.address;
        let login = base64(format!("p0:{}", gate.shared.token).as_bytes());
        let _alive = gate.start()?;
        let request = format!(
            "CONNECT h.invalid:443 HTTP/1.1\r\nProxy-Authorization: Basic {login}\r\n\r\n"
        );
        let answer = ask(address, &request)?;
        assert!(answer.starts_with("HTTP/1.1 502 "), "{answer}");
        assert!(got.recv_timeout(HEAD_TIMEOUT)?, "the gate kept the socket");
        let answer = ask(address, &request)?;
        assert_eq!(answer, "HTTP/1.1 200 Connection established\r\n\r\nhello");
        Ok(())
    }
}
