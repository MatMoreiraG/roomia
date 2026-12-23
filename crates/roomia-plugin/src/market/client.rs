//! Fetch, verify and cache the signed marketplace feeds.
//!
//! The client downloads `<base>/plugins/{verified,community,revoked}.toml` and their
//! `.sig` files over HTTPS, verifies each with the pinned keys against persistent
//! rollback state and keeps the last verified copy for offline use. Everything lives in
//! one private directory (`Paths::market`):
//!
//! - `FEED.state`: rollback checkpoint written by `market::verify` (`FEED.state.lock` and
//!   `FEED.state.tmp.N` are reserved for it)
//! - `FEED.toml` and `FEED.toml.sig`: the last verified bytes and signature
//!
//! The first run of a feed initializes its state. A feed that has no state file but does
//! have a cached copy or a lock file ran before, so the missing state is an error. It is
//! never initialized again silently, since an old signed copy cannot prove freshness.

use std::{
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::Context as _;
use chrono::{DateTime, TimeDelta, Utc};
use ed25519_dalek::VerifyingKey;
use url::Url;

use super::{Channel, Index, State, keys::PINNED_KEYS};
use crate::{
    grants::Grants,
    install::{self, Paths},
    revocation::{self, Revocations},
};

/// Where the feeds are published unless the caller names another base.
pub const DEFAULT_BASE: &str = "https://roomia.dev";

/// Each downloaded file is cut off at this size.
pub const MAX_FEED_BYTES: u64 = 1024 * 1024;

/// A feed whose signed timestamp is older than this many days is refused.
pub const MAX_AGE_DAYS: i64 = 14;

const FETCH_SECONDS: &str = "30";

/// The pinned keys of this build. Tests and other callers pass their own list instead.
pub fn pinned_keys() -> &'static [[u8; 32]] {
    PINNED_KEYS
}

/// One signed feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Feed {
    Verified,
    Community,
    Revoked,
}

impl Feed {
    pub const ALL: [Self; 3] = [Self::Revoked, Self::Verified, Self::Community];

    pub fn name(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Community => "community",
            Self::Revoked => "revoked",
        }
    }

    fn file(self) -> String {
        format!("{}.toml", self.name())
    }

    fn state_file(self) -> String {
        format!("{}.state", self.name())
    }

    fn channel(self) -> Option<Channel> {
        match self {
            Self::Verified => Some(Channel::Verified),
            Self::Community => Some(Channel::Community),
            Self::Revoked => None,
        }
    }
}

impl From<Channel> for Feed {
    fn from(channel: Channel) -> Self {
        match channel {
            Channel::Verified => Self::Verified,
            Channel::Community => Self::Community,
        }
    }
}

impl std::fmt::Display for Feed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// The label users see for a channel.
pub fn channel_label(channel: Channel) -> &'static str {
    match channel {
        Channel::Verified => "verified",
        Channel::Community => "community (unverified)",
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("no marketplace key is pinned in this build")]
    NoKey,
    #[error("a pinned marketplace key is not a valid Ed25519 public key")]
    BadKey,
    #[error("the marketplace base URL must be HTTPS without credentials, a query or a fragment")]
    BadBase,
    #[error("the {feed} feed was published {age_days} days ago, over the {MAX_AGE_DAYS} day limit")]
    Stale { feed: Feed, age_days: i64 },
    #[error(
        "the rollback state of the {feed} feed is missing ({path}) but an earlier run left \
         files behind. The feed will not be initialized again on its own. Recover it from a \
         trusted baseline"
    )]
    StateMissing { feed: Feed, path: String },
    #[error("no cached {0} feed. Run `roomia plugin market refresh` first")]
    NoCache(Feed),
    #[error("the {feed} file {file} exceeds {MAX_FEED_BYTES} bytes")]
    TooLarge { feed: Feed, file: String },
    #[error("could not fetch {url}: {message}")]
    Fetch { url: String, message: String },
    #[error("the {feed} feed was refused: {source}")]
    Verify {
        feed: Feed,
        #[source]
        source: super::Error,
    },
    #[error("marketplace files: {0}")]
    Io(#[from] io::Error),
}

/// Download one URL. Tests give bytes without a network.
pub trait Fetch {
    fn fetch(&self, url: &Url) -> anyhow::Result<Vec<u8>>;
}

impl<F: Fn(&Url) -> anyhow::Result<Vec<u8>>> Fetch for F {
    fn fetch(&self, url: &Url) -> anyhow::Result<Vec<u8>> {
        self(url)
    }
}

/// Download with curl: HTTPS only, no credentials, at most three redirects and none to
/// HTTP, 30 seconds, 1 MiB.
pub struct Curl;

impl Fetch for Curl {
    fn fetch(&self, url: &Url) -> anyhow::Result<Vec<u8>> {
        anyhow::ensure!(
            url.scheme() == "https"
                && url.host().is_some()
                && url.username().is_empty()
                && url.password().is_none(),
            "marketplace URLs must use HTTPS without credentials"
        );
        let mut child = roomia_core::platform::os::programs::command("curl")
            .args([
                "--disable",
                "--fail",
                "--silent",
                "--location",
                "--max-redirs",
                "3",
                "--max-time",
                FETCH_SECONDS,
                "--proto",
                "=https",
                "--proto-redir",
                "=https",
                "--max-filesize",
            ])
            .arg(MAX_FEED_BYTES.to_string())
            .arg("--")
            .arg(url.as_str())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("starting curl")?;
        let mut body = Vec::new();
        let read = child
            .stdout
            .take()
            .expect("curl stdout is piped")
            .take(MAX_FEED_BYTES + 1)
            .read_to_end(&mut body);
        if read.is_err() || body.len() as u64 > MAX_FEED_BYTES {
            let _ = child.kill();
        }
        let status = child.wait()?;
        read?;
        anyhow::ensure!(
            body.len() as u64 <= MAX_FEED_BYTES,
            "the response exceeds {MAX_FEED_BYTES} bytes"
        );
        anyhow::ensure!(status.success(), "curl failed ({status})");
        Ok(body)
    }
}

/// Everything a client call needs besides the network.
#[derive(Debug, Clone, Copy)]
pub struct Config<'a> {
    /// Accepted public keys. A feed is valid when any of them verifies it.
    pub keys: &'a [[u8; 32]],
    /// Base URL; the feeds are at `<base>/plugins/...`.
    pub base: &'a str,
    /// The private directory for state files and cached copies.
    pub dir: &'a Path,
}

impl<'a> Config<'a> {
    /// The keys pinned in this build, the default base and the user's market directory.
    pub fn standard(dir: &'a Path) -> Self {
        Self {
            keys: PINNED_KEYS,
            base: DEFAULT_BASE,
            dir,
        }
    }

    fn keys(&self) -> Result<Vec<VerifyingKey>, Error> {
        if self.keys.is_empty() {
            return Err(Error::NoKey);
        }
        self.keys
            .iter()
            .map(|key| VerifyingKey::from_bytes(key).map_err(|_| Error::BadKey))
            .collect()
    }

    fn url(&self, name: &str) -> Result<Url, Error> {
        let base = Url::parse(self.base).map_err(|_| Error::BadBase)?;
        if base.scheme() != "https"
            || base.host().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.query().is_some()
            || base.fragment().is_some()
        {
            return Err(Error::BadBase);
        }
        let text = format!("{}/plugins/{name}", base.as_str().trim_end_matches('/'));
        Url::parse(&text).map_err(|_| Error::BadBase)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }
}

/// The outcome of each feed. One feed failing does not stop the others, so a broken
/// community feed never delays a revocation.
#[derive(Debug)]
pub struct Report {
    pub verified: Result<Index, Error>,
    pub community: Result<Index, Error>,
    pub revoked: Result<Revocations, Error>,
}

impl Report {
    /// Every failure, in feed order.
    pub fn errors(&self) -> Vec<(Feed, &Error)> {
        [
            (Feed::Revoked, self.revoked.as_ref().err()),
            (Feed::Verified, self.verified.as_ref().err()),
            (Feed::Community, self.community.as_ref().err()),
        ]
        .into_iter()
        .filter_map(|(feed, error)| Some((feed, error?)))
        .collect()
    }
}

enum Verified {
    Index(Index),
    Revocations(Revocations),
}

/// Fetch, verify and cache all three feeds. Fails as a whole only when nothing can be
/// tried: no pinned key, a bad base URL or an unusable directory.
pub fn refresh(
    config: &Config<'_>,
    fetch: &dyn Fetch,
    now: DateTime<Utc>,
) -> Result<Report, Error> {
    let keys = config.keys()?;
    config.url("")?;
    create_private_dir(config.dir)?;
    let run = |feed| {
        refresh_feed(config, &keys, fetch, now, feed).map(|verified| match verified {
            Verified::Index(index) => (Some(index), None),
            Verified::Revocations(list) => (None, Some(list)),
        })
    };
    let revoked = run(Feed::Revoked).map(|(_, list)| list.expect("revocation list"));
    let verified = run(Feed::Verified).map(|(index, _)| index.expect("index"));
    let community = run(Feed::Community).map(|(index, _)| index.expect("index"));
    Ok(Report {
        verified,
        community,
        revoked,
    })
}

fn refresh_feed(
    config: &Config<'_>,
    keys: &[VerifyingKey],
    fetch: &dyn Fetch,
    now: DateTime<Utc>,
    feed: Feed,
) -> Result<Verified, Error> {
    // Decide the state mode first, so a lost state file fails before any download.
    let state_path = config.path(&feed.state_file());
    let initialize = needs_initialization(config, feed, &state_path)?;
    let state = if initialize {
        State::Initialize(&state_path)
    } else {
        State::Existing(&state_path)
    };
    let name = feed.file();
    let bytes = fetch_capped(config, fetch, feed, &name)?;
    let signature = fetch_capped(config, fetch, feed, &format!("{name}.sig"))?;
    let verified = verify_feed(feed, keys, &bytes, &signature, state)?;
    check_fresh(feed, timestamp(&verified), now)?;
    // Both files are replaced only after the whole feed passed. A crash between the two
    // writes leaves a pair that fails verification, and the next refresh repairs it.
    write_private(&config.path(&name), &bytes)?;
    write_private(&config.path(&format!("{name}.sig")), &signature)?;
    Ok(verified)
}

fn needs_initialization(config: &Config<'_>, feed: Feed, state: &Path) -> Result<bool, Error> {
    if exists(state)? {
        return Ok(false);
    }
    let name = feed.file();
    let mut lock = state.as_os_str().to_owned();
    lock.push(".lock");
    let earlier_run = exists(Path::new(&lock))?
        || exists(&config.path(&name))?
        || exists(&config.path(&format!("{name}.sig")))?;
    if earlier_run {
        return Err(Error::StateMissing {
            feed,
            path: state.display().to_string(),
        });
    }
    Ok(true)
}

fn exists(path: &Path) -> Result<bool, Error> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn fetch_capped(
    config: &Config<'_>,
    fetch: &dyn Fetch,
    feed: Feed,
    name: &str,
) -> Result<Vec<u8>, Error> {
    let url = config.url(name)?;
    let bytes = fetch.fetch(&url).map_err(|error| Error::Fetch {
        url: url.to_string(),
        message: format!("{error:#}"),
    })?;
    if bytes.len() as u64 > MAX_FEED_BYTES {
        return Err(Error::TooLarge {
            feed,
            file: name.into(),
        });
    }
    Ok(bytes)
}

fn verify_feed(
    feed: Feed,
    keys: &[VerifyingKey],
    bytes: &[u8],
    signature: &[u8],
    state: State<'_>,
) -> Result<Verified, Error> {
    let mut failure = super::Error::Signature;
    for key in keys {
        let result = match feed.channel() {
            Some(channel) => {
                super::verify(channel, key, bytes, signature, state).map(Verified::Index)
            }
            None => revocation::verify(key, bytes, signature, state).map(Verified::Revocations),
        };
        match result {
            Ok(verified) => return Ok(verified),
            // Only a signature that this key did not make moves on to the next key.
            Err(super::Error::Signature) => failure = super::Error::Signature,
            Err(error) => {
                failure = error;
                break;
            }
        }
    }
    Err(Error::Verify {
        feed,
        source: failure,
    })
}

fn timestamp(verified: &Verified) -> DateTime<Utc> {
    match verified {
        Verified::Index(index) => index.timestamp(),
        Verified::Revocations(list) => list.timestamp(),
    }
}

fn check_fresh(feed: Feed, signed: DateTime<Utc>, now: DateTime<Utc>) -> Result<(), Error> {
    let age = now.signed_duration_since(signed);
    if age > TimeDelta::days(MAX_AGE_DAYS) {
        return Err(Error::Stale {
            feed,
            age_days: age.num_days(),
        });
    }
    Ok(())
}

fn load_feed(config: &Config<'_>, keys: &[VerifyingKey], feed: Feed) -> Result<Verified, Error> {
    let name = feed.file();
    let read = |path: PathBuf| match fs::read(path) {
        Ok(bytes) => Ok(bytes),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Err(Error::NoCache(feed)),
        Err(error) => Err(error.into()),
    };
    let bytes = read(config.path(&name))?;
    let signature = read(config.path(&format!("{name}.sig")))?;
    let state_path = config.path(&feed.state_file());
    // A cached copy is accepted only against the state it was verified with.
    if !exists(&state_path)? {
        return Err(Error::StateMissing {
            feed,
            path: state_path.display().to_string(),
        });
    }
    verify_feed(feed, keys, &bytes, &signature, State::Existing(&state_path))
}

/// The last verified copy of a channel, checked again against the pinned keys and the
/// rollback state. It does not need the network and does not check freshness: compare
/// `Index::timestamp` with `is_fresh`.
pub fn load_index(config: &Config<'_>, channel: Channel) -> Result<Index, Error> {
    match load_feed(config, &config.keys()?, channel.into())? {
        Verified::Index(index) => Ok(index),
        Verified::Revocations(_) => unreachable!("a channel feed is an index"),
    }
}

/// The last verified revocation list. None when no refresh ever stored one. A stored
/// copy that no longer verifies is an error: a broken cache never means "nobody is
/// revoked".
pub fn load_revocations(config: &Config<'_>) -> Result<Option<Revocations>, Error> {
    let name = Feed::Revoked.file();
    if !exists(&config.path(&name))? && !exists(&config.path(&format!("{name}.sig")))? {
        return Ok(None);
    }
    match load_feed(config, &config.keys()?, Feed::Revoked)? {
        Verified::Revocations(list) => Ok(Some(list)),
        Verified::Index(_) => unreachable!("the revoked feed is a revocation list"),
    }
}

/// The revocation list for a plugin about to run, from this build's pinned keys and the
/// user's market directory.
pub fn revocations_for(paths: &Paths) -> anyhow::Result<Option<Revocations>> {
    let dir = paths.market();
    Ok(load_revocations(&Config::standard(&dir))?)
}

/// True while a signed timestamp is within the freshness window.
pub fn is_fresh(signed: DateTime<Utc>, now: DateTime<Utc>) -> bool {
    check_fresh(Feed::Verified, signed, now).is_ok()
}

/// Revoke every grant of each installed plugin that the list bans. The plugin's files and
/// data stay. A running plugin sees its grants vanish and is stopped by its broker, so
/// there is no separate stop step here. Returns each plugin id with the signed reason.
/// An install that cannot be read is matched by id only; `renew_installed` reports the rest.
pub fn quarantine_installed(
    paths: &Paths,
    revocations: &Revocations,
) -> anyhow::Result<Vec<(String, String)>> {
    let installed = install::list(paths)?;
    let hits = revocations.revoked(&installed.plugins);
    let broken: Vec<_> = installed
        .broken
        .iter()
        .filter_map(|plugin| Some((&plugin.id, revocations.banned_id(&plugin.id)?)))
        .collect();
    if hits.is_empty() && broken.is_empty() {
        return Ok(Vec::new());
    }
    Grants::update(&paths.grants(), |grants| {
        let mut done = Vec::new();
        for revoked in hits {
            revoked.quarantine(grants, |_| Ok::<(), std::convert::Infallible>(()))?;
            done.push((revoked.plugin().id.clone(), revoked.reason().to_owned()));
        }
        for (id, reason) in broken {
            grants.revoke_id(id, None);
            done.push((id.clone(), reason.to_owned()));
        }
        Ok(done)
    })
}

/// Renew the lease of every installed plugin the list does not ban. The lease means
/// "checked recently against the revocation list"; the grants themselves never change.
/// A revoked plugin keeps its old lease and is never renewed. Returns the renewed
/// plugin ids, in install order. An install that cannot be read is an error that names it,
/// after every other lease was renewed.
pub fn renew_installed(
    paths: &Paths,
    revocations: &Revocations,
    now: DateTime<Utc>,
) -> anyhow::Result<Vec<String>> {
    let installed = install::list(paths)?;
    let kept: Vec<_> = installed
        .plugins
        .iter()
        .filter(|plugin| revocations.check(plugin).is_ok())
        .collect();
    let mut done = Vec::new();
    if !kept.is_empty() {
        Grants::update(&paths.grants(), |grants| {
            for plugin in kept {
                grants.renew(plugin, now)?;
                done.push(plugin.id.clone());
            }
            Ok(())
        })?;
    }
    let skipped: Vec<_> = installed
        .broken
        .iter()
        .filter(|plugin| revocations.banned_id(&plugin.id).is_none())
        .map(|plugin| format!("{} ({})", plugin.id, plugin.reason))
        .collect();
    anyhow::ensure!(
        skipped.is_empty(),
        "cannot read {}; the leases of the other plugins were renewed",
        skipped.join(", ")
    );
    Ok(done)
}

fn create_private_dir(dir: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use io::Write as _;
    let parent = path.parent().unwrap_or(Path::new("."));
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist(path).map_err(|error| error.error)?;
    roomia_core::platform::os::fs::sync_dir(parent)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::BTreeMap};

    use ed25519_dalek::{Signer, SigningKey};

    use super::*;

    const ENTRY: &str = "[[entries]]\nid = 'hello'\nname = 'Hello'\nversion = '1.0.0'\n\
        source = 'https://example.test/repo'\n\
        commit = 'bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb'\n\
        module_sha256 = 'aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa'\n";

    fn key() -> SigningKey {
        SigningKey::from_bytes(&[9; 32])
    }

    fn pinned() -> [[u8; 32]; 1] {
        [key().verifying_key().to_bytes()]
    }

    fn stamp(time: DateTime<Utc>) -> String {
        time.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    }

    fn index_text(channel: &str, generated: u64, time: DateTime<Utc>) -> String {
        format!(
            "channel = '{channel}'\ngenerated = {generated}\ntimestamp = '{}'\n{ENTRY}",
            stamp(time)
        )
    }

    fn list_text(generated: u64, time: DateTime<Utc>) -> String {
        format!(
            "generated = {generated}\ntimestamp = '{}'\n[[revocations]]\nid = 'bad'\n\
             reason = 'withdrawn'\n",
            stamp(time)
        )
    }

    /// A fake server: file name to bytes, plus every URL asked for.
    #[derive(Default)]
    struct Server {
        files: RefCell<BTreeMap<String, Vec<u8>>>,
        asked: RefCell<Vec<String>>,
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

        fn publish(&self, generated: u64, time: DateTime<Utc>) {
            self.put(
                "verified.toml",
                &index_text("verified", generated, time),
                &key(),
            );
            self.put(
                "community.toml",
                &index_text("community", generated, time),
                &key(),
            );
            self.put("revoked.toml", &list_text(generated, time), &key());
        }
    }

    impl Fetch for Server {
        fn fetch(&self, url: &Url) -> anyhow::Result<Vec<u8>> {
            self.asked.borrow_mut().push(url.to_string());
            let name = url.path().strip_prefix("/plugins/").unwrap_or("?");
            self.files
                .borrow()
                .get(name)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("404"))
        }
    }

    fn config<'a>(keys: &'a [[u8; 32]], dir: &'a Path) -> Config<'a> {
        Config {
            keys,
            base: DEFAULT_BASE,
            dir,
        }
    }

    fn now() -> DateTime<Utc> {
        Utc::now()
    }

    fn is_signature_failure(error: &Error) -> bool {
        matches!(
            error,
            Error::Verify {
                source: super::super::Error::Signature,
                ..
            }
        )
    }

    #[test]
    fn a_good_feed_is_verified_cached_and_loaded_offline() {
        let dir = tempfile::tempdir().unwrap();
        let keys = pinned();
        let config = config(&keys, dir.path());
        let server = Server::default();
        server.publish(1, now());
        let report = refresh(&config, &server, now()).unwrap();
        assert!(report.errors().is_empty(), "{:?}", report.errors());
        let verified = report.verified.unwrap();
        assert_eq!(verified.generated(), 1);
        assert_eq!(verified.entries()[0].id, "hello");
        assert_eq!(report.community.unwrap().channel(), Channel::Community);
        assert_eq!(report.revoked.unwrap().generated(), 1);

        let asked = server.asked.borrow().clone();
        assert_eq!(asked.len(), 6);
        assert!(asked.contains(&"https://roomia.dev/plugins/verified.toml.sig".to_owned()));
        assert!(asked.contains(&"https://roomia.dev/plugins/revoked.toml".to_owned()));

        // Offline: no fetch, the cached copy verifies against the saved state.
        let cached = load_index(&config, Channel::Verified).unwrap();
        assert_eq!(cached.generated(), 1);
        assert!(load_revocations(&config).unwrap().is_some());
        // A second refresh of the same bytes is an idempotent replay.
        assert!(
            refresh(&config, &server, now())
                .unwrap()
                .errors()
                .is_empty()
        );
        // An empty directory has no cache and no revocation list.
        let empty = tempfile::tempdir().unwrap();
        assert!(matches!(
            load_index(&self::config(&keys, empty.path()), Channel::Verified),
            Err(Error::NoCache(Feed::Verified))
        ));
        assert!(
            load_revocations(&self::config(&keys, empty.path()))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_bad_signature_is_refused_and_leaves_no_state_or_cache() {
        let dir = tempfile::tempdir().unwrap();
        let keys = pinned();
        let config = config(&keys, dir.path());
        let server = Server::default();
        server.publish(1, now());
        let other = SigningKey::from_bytes(&[3; 32]);
        server.put("verified.toml", &index_text("verified", 2, now()), &other);
        let report = refresh(&config, &server, now()).unwrap();
        assert!(is_signature_failure(report.verified.as_ref().unwrap_err()));
        assert!(!dir.path().join("verified.state").exists());
        assert!(!dir.path().join("verified.toml").exists());
        // The other feeds are independent.
        assert!(report.community.is_ok());
        assert!(report.revoked.is_ok());
    }

    #[test]
    fn an_older_generation_is_refused_and_the_cache_keeps_the_newer_copy() {
        let dir = tempfile::tempdir().unwrap();
        let keys = pinned();
        let config = config(&keys, dir.path());
        let server = Server::default();
        server.publish(5, now());
        assert!(
            refresh(&config, &server, now())
                .unwrap()
                .errors()
                .is_empty()
        );
        server.publish(4, now());
        let report = refresh(&config, &server, now()).unwrap();
        for error in [
            report.verified.as_ref().unwrap_err(),
            report.community.as_ref().unwrap_err(),
            report.revoked.as_ref().unwrap_err(),
        ] {
            assert!(matches!(
                error,
                Error::Verify {
                    source: super::super::Error::Rollback {
                        accepted: 5,
                        received: 4
                    },
                    ..
                }
            ));
        }
        assert_eq!(
            load_index(&config, Channel::Verified).unwrap().generated(),
            5
        );
    }

    #[test]
    fn a_feed_older_than_fourteen_days_is_refused_with_its_age() {
        let dir = tempfile::tempdir().unwrap();
        let keys = pinned();
        let config = config(&keys, dir.path());
        let server = Server::default();
        server.publish(1, now() - TimeDelta::days(15));
        let report = refresh(&config, &server, now()).unwrap();
        let error = report.verified.as_ref().unwrap_err();
        assert!(
            matches!(error, Error::Stale { age_days: 15, .. }),
            "{error}"
        );
        assert!(error.to_string().contains("15 days ago"));
        assert!(report.revoked.is_err());
        // A stale feed is never cached.
        assert!(!dir.path().join("verified.toml").exists());

        let fresh_dir = tempfile::tempdir().unwrap();
        server.publish(1, now() - TimeDelta::days(13));
        let report = refresh(&self::config(&keys, fresh_dir.path()), &server, now()).unwrap();
        assert!(report.errors().is_empty());
        assert!(is_fresh(now() - TimeDelta::days(13), now()));
        assert!(!is_fresh(now() - TimeDelta::days(15), now()));
    }

    #[test]
    fn an_empty_pinned_list_is_refused_before_any_download() {
        let dir = tempfile::tempdir().unwrap();
        let server = Server::default();
        server.publish(1, now());
        let error = refresh(&config(&[], dir.path()), &server, now()).unwrap_err();
        assert!(matches!(error, Error::NoKey));
        assert_eq!(
            error.to_string(),
            "no marketplace key is pinned in this build"
        );
        assert!(server.asked.borrow().is_empty());
        assert!(matches!(
            load_index(&config(&[], dir.path()), Channel::Verified),
            Err(Error::NoKey)
        ));
        assert_eq!(PINNED_KEYS.len(), 1);
    }

    #[test]
    fn a_missing_state_file_after_the_first_run_is_never_reinitialized() {
        let dir = tempfile::tempdir().unwrap();
        let keys = pinned();
        let config = config(&keys, dir.path());
        let server = Server::default();
        server.publish(2, now());
        assert!(
            refresh(&config, &server, now())
                .unwrap()
                .errors()
                .is_empty()
        );
        fs::remove_file(dir.path().join("verified.state")).unwrap();
        server.asked.borrow_mut().clear();
        let report = refresh(&config, &server, now()).unwrap();
        assert!(matches!(
            report.verified,
            Err(Error::StateMissing {
                feed: Feed::Verified,
                ..
            })
        ));
        assert!(!dir.path().join("verified.state").exists());
        assert!(
            !server
                .asked
                .borrow()
                .iter()
                .any(|url| url.contains("verified"))
        );
        assert!(report.community.is_ok());
        assert!(matches!(
            load_index(&config, Channel::Verified),
            Err(Error::StateMissing { .. })
        ));
        // Losing the state and the cached copy but not the lock is also a prior run.
        fs::remove_file(dir.path().join("verified.toml")).unwrap();
        fs::remove_file(dir.path().join("verified.toml.sig")).unwrap();
        assert!(matches!(
            refresh(&config, &server, now()).unwrap().verified,
            Err(Error::StateMissing { .. })
        ));
    }

    #[test]
    fn a_community_signature_offered_as_verified_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let keys = pinned();
        let config = config(&keys, dir.path());
        let server = Server::default();
        server.publish(1, now());
        let community = server.files.borrow()["community.toml"].clone();
        let signature = server.files.borrow()["community.toml.sig"].clone();
        server
            .files
            .borrow_mut()
            .insert("verified.toml".into(), community);
        server
            .files
            .borrow_mut()
            .insert("verified.toml.sig".into(), signature);
        let report = refresh(&config, &server, now()).unwrap();
        assert!(matches!(
            report.verified,
            Err(Error::Verify {
                source: super::super::Error::Channel,
                ..
            })
        ));
        assert!(report.community.is_ok());
        assert!(!dir.path().join("verified.toml").exists());
    }

    #[test]
    fn a_revocation_list_cannot_stand_in_for_an_index() {
        let dir = tempfile::tempdir().unwrap();
        let keys = pinned();
        let config = config(&keys, dir.path());
        let server = Server::default();
        server.publish(1, now());
        let list = server.files.borrow()["revoked.toml"].clone();
        let signature = server.files.borrow()["revoked.toml.sig"].clone();
        server
            .files
            .borrow_mut()
            .insert("verified.toml".into(), list);
        server
            .files
            .borrow_mut()
            .insert("verified.toml.sig".into(), signature);
        assert!(refresh(&config, &server, now()).unwrap().verified.is_err());
    }

    #[test]
    fn a_corrupt_cached_revocation_list_is_an_error_not_an_empty_list() {
        let dir = tempfile::tempdir().unwrap();
        let keys = pinned();
        let config = config(&keys, dir.path());
        let server = Server::default();
        server.publish(1, now());
        refresh(&config, &server, now()).unwrap();
        fs::write(dir.path().join("revoked.toml"), b"generated = 1\n").unwrap();
        assert!(matches!(
            load_revocations(&config),
            Err(Error::Verify { .. })
        ));
    }

    #[test]
    fn the_base_must_be_https_and_each_file_is_capped() {
        let dir = tempfile::tempdir().unwrap();
        let keys = pinned();
        let server = Server::default();
        server.publish(1, now());
        for base in [
            "http://roomia.dev",
            "https://user:pw@roomia.dev",
            "https://roomia.dev/?x=1",
            "file:///tmp",
            "nonsense",
        ] {
            let bad = Config {
                base,
                ..config(&keys, dir.path())
            };
            assert!(matches!(refresh(&bad, &server, now()), Err(Error::BadBase)));
        }
        let trailing = Config {
            base: "https://example.test/base/",
            ..config(&keys, dir.path())
        };
        assert_eq!(
            trailing.url("verified.toml").unwrap().as_str(),
            "https://example.test/base/plugins/verified.toml"
        );
        server.files.borrow_mut().insert(
            "verified.toml".into(),
            vec![b'#'; MAX_FEED_BYTES as usize + 1],
        );
        let report = refresh(&config(&keys, dir.path()), &server, now()).unwrap();
        assert!(matches!(report.verified, Err(Error::TooLarge { .. })));
    }

    #[test]
    fn any_pinned_key_may_sign() {
        let dir = tempfile::tempdir().unwrap();
        let other = SigningKey::from_bytes(&[4; 32]).verifying_key().to_bytes();
        let keys = [other, pinned()[0]];
        let server = Server::default();
        server.publish(1, now());
        let report = refresh(&config(&keys, dir.path()), &server, now()).unwrap();
        assert!(report.errors().is_empty(), "{:?}", report.errors());
    }

    #[test]
    fn a_verified_list_renews_the_leases_of_unbanned_installs_only() {
        use crate::{grants::By, install::tests::folder};

        let temp = tempfile::tempdir().unwrap();
        let paths =
            install::Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        let hello = folder().unwrap();
        install::Package::open(hello.path().as_os_str())
            .unwrap()
            .install(&paths, By::Terminal, &[])
            .unwrap()
            .installed_path()
            .unwrap();
        let bye = folder().unwrap();
        let manifest_path = bye.path().join(crate::manifest::FILE_NAME);
        let text = fs::read_to_string(&manifest_path)
            .unwrap()
            .replace("id = \"hello\"", "id = \"bye\"");
        fs::write(&manifest_path, text).unwrap();
        install::Package::open(bye.path().as_os_str())
            .unwrap()
            .install(&paths, By::Terminal, &[])
            .unwrap()
            .installed_path()
            .unwrap();

        let now = now();
        let old = now - TimeDelta::days(10);
        let installed = install::list(&paths).unwrap().plugins;
        assert_eq!(installed.len(), 2);
        Grants::update(&paths.grants(), |grants| {
            for plugin in &installed {
                grants.renew(plugin, old)?;
            }
            Ok(())
        })
        .unwrap();

        let state = tempfile::tempdir().unwrap();
        let text = format!(
            "generated = 1\ntimestamp = '{}'\n[[revocations]]\nid = 'hello'\n\
             reason = 'withdrawn'\n",
            stamp(now)
        );
        let signature = key().sign(text.as_bytes()).to_bytes();
        let list = revocation::verify(
            &key().verifying_key(),
            text.as_bytes(),
            &signature,
            State::Initialize(&state.path().join("revoked.state")),
        )
        .unwrap();

        assert_eq!(quarantine_installed(&paths, &list).unwrap().len(), 1);
        assert_eq!(
            renew_installed(&paths, &list, now).unwrap(),
            ["bye".to_owned()]
        );
        let grants = Grants::read(&paths.grants()).unwrap();
        let installed = install::list(&paths).unwrap().plugins;
        let manifest = |id: &str| installed.iter().find(|plugin| plugin.id == id).unwrap();
        assert_eq!(grants.lease(manifest("bye")).unwrap().last_check, now);
        assert!(grants.is_granted(manifest("bye"), "settings", now));
        let hello = manifest("hello");
        assert_eq!(grants.lease(hello).unwrap().last_check, old);
        assert!(!grants.has_consent(hello, "settings"));
    }

    #[test]
    fn a_broken_install_is_banned_by_id_and_does_not_stop_the_other_renewals() {
        use crate::{grants::By, install::tests::folder};

        let temp = tempfile::tempdir().unwrap();
        let paths =
            install::Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
        let hello = folder().unwrap();
        install::Package::open(hello.path().as_os_str())
            .unwrap()
            .install(&paths, By::Terminal, &[])
            .unwrap()
            .installed_path()
            .unwrap();
        let installed = install::list(&paths).unwrap().plugins;
        let plugin = &installed[0];
        let bad = paths.plugins.join("bad/1.0.0");
        fs::create_dir_all(&bad).unwrap();
        fs::write(bad.join(crate::manifest::FILE_NAME), "schema = 1\n").unwrap();
        // A grant left by the version that could still be read.
        let text = fs::read_to_string(paths.grants()).unwrap();
        fs::write(paths.grants(), text.replace("hello", "bad") + &text).unwrap();
        let grants = Grants::read(&paths.grants()).unwrap();
        assert!(grants.id_grant_count("bad") > 0);

        let now = now();
        let list = |generated: u64, id: &str| {
            let state = tempfile::tempdir().unwrap();
            let text = list_text(generated, now).replace("id = 'bad'", &format!("id = '{id}'"));
            let signature = key().sign(text.as_bytes()).to_bytes();
            revocation::verify(
                &key().verifying_key(),
                text.as_bytes(),
                &signature,
                State::Initialize(&state.path().join("revoked.state")),
            )
            .unwrap()
        };

        // Not banned: named with its reason, after the readable plugin was renewed.
        let other = list(1, "other");
        assert!(quarantine_installed(&paths, &other).unwrap().is_empty());
        let error = renew_installed(&paths, &other, now)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("bad (") && error.contains("id is required"),
            "{error}"
        );
        let grants = Grants::read(&paths.grants()).unwrap();
        assert_eq!(grants.lease(plugin).unwrap().last_check, now);

        // Banned by id: its grants go although its manifest cannot be read.
        let banned = list(2, "bad");
        assert_eq!(
            quarantine_installed(&paths, &banned).unwrap(),
            [("bad".to_owned(), "withdrawn".to_owned())]
        );
        assert_eq!(renew_installed(&paths, &banned, now).unwrap(), ["hello"]);
        let grants = Grants::read(&paths.grants()).unwrap();
        assert_eq!(grants.id_grant_count("bad"), 0);
        assert!(grants.id_grant_count("hello") > 0);
    }

    #[test]
    fn labels_name_the_review_status() {
        assert_eq!(channel_label(Channel::Verified), "verified");
        assert_eq!(channel_label(Channel::Community), "community (unverified)");
    }
}
