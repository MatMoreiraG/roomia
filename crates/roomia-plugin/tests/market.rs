use std::{fs, io, path::Path};

use chrono::{DateTime, TimeDelta, Utc};
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use roomia_plugin::{
    grants::{By, Grants},
    lease::{self, Outcome},
    manifest::Manifest,
    market::{self, Channel, Error, State},
    revocation,
};
use tempfile::tempdir;

const TIME: &str = "2026-12-12T10:04:00Z";
const ENTRY: &str = r#"[[entries]]
id = "hello"
name = "Hello"
version = "1.0.0"
source = "https://example.test/repo"
commit = "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB"
module_sha256 = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
"#;
const BAN: &str = r#"[[revocations]]
id = "bad"
reason = "withdrawn"
"#;
const HASH_BAN: &str = r#"[[revocations]]
module_sha256 = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA"
reason = "unsafe module"
"#;

fn signing_key() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

fn index(generated: u64, entries: &str) -> String {
    format!("channel = 'verified'\ngenerated = {generated}\ntimestamp = '{TIME}'\n{entries}")
}

fn list(generated: u64, records: &str) -> String {
    format!("generated = {generated}\ntimestamp = '{TIME}'\n{records}")
}

fn verify_index(text: &str, state: State<'_>) -> Result<market::Index, Error> {
    let key = signing_key();
    let bytes = text.as_bytes();
    market::verify(
        Channel::Verified,
        &key.verifying_key(),
        bytes,
        &key.sign(bytes).to_bytes(),
        state,
    )
}

fn verify_list(text: &str, state: State<'_>) -> Result<revocation::Revocations, Error> {
    let key = signing_key();
    let bytes = text.as_bytes();
    revocation::verify(
        &key.verifying_key(),
        bytes,
        &key.sign(bytes).to_bytes(),
        state,
    )
}

#[test]
fn signed_empty_and_populated_indexes_and_both_commit_sizes() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("index");
    let empty = verify_index(&index(0, "entries = []"), State::Initialize(&path)).unwrap();
    assert!(empty.entries().is_empty());
    assert_eq!(empty.channel(), Channel::Verified);
    assert_eq!(empty.generated(), 0);
    assert_eq!(empty.timestamp(), time());

    for size in [40, 64] {
        let text = index(
            size,
            &ENTRY.replace(&"B".repeat(40), &"B".repeat(size as usize)),
        );
        let verified = verify_index(&text, State::Existing(&path)).unwrap();
        let entry = &verified.entries()[0];
        assert_eq!(entry.id, "hello");
        assert_eq!(entry.name, "Hello");
        assert_eq!(entry.version, "1.0.0");
        assert_eq!(entry.source, "https://example.test/repo");
        assert_eq!(entry.commit, "b".repeat(size as usize));
        assert_eq!(entry.module_sha256, "a".repeat(64));
    }
}

#[test]
fn display_names_are_required_and_count_unicode_characters() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("state");
    let check = |entry: &str| verify_index(&index(1, entry), State::Initialize(&path));
    assert!(matches!(
        check(&ENTRY.replace("name = \"Hello\"\n", "")),
        Err(Error::Document(_))
    ));
    for name in [
        "",
        " Hello",
        "Hello\u{a0}",
        "A\\nB",
        "A\\tB",
        "A\\u007fB",
        &"é".repeat(65),
    ] {
        assert!(
            matches!(check(&ENTRY.replace("Hello", name)), Err(Error::Name)),
            "{name:?}"
        );
    }
    assert!(!path.exists());
    let name = "é".repeat(64);
    let verified = check(&ENTRY.replace("Hello", &name)).unwrap();
    assert_eq!(verified.entries()[0].name, name);
    let one = index(2, &ENTRY.replace("Hello", "星"));
    verify_index(&one, State::Existing(&path)).unwrap();
}

#[test]
fn signed_channel_cannot_be_substituted() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("state");
    let community = index(1, ENTRY).replace("verified", "community");
    assert!(matches!(
        verify_index(&community, State::Initialize(&path)),
        Err(Error::Channel)
    ));
    let key = signing_key();
    let bytes = community.as_bytes();
    let verified = market::verify(
        Channel::Community,
        &key.verifying_key(),
        bytes,
        &key.sign(bytes).to_bytes(),
        State::Initialize(&path),
    )
    .unwrap();
    assert_eq!(verified.channel(), Channel::Community);
    assert!(matches!(
        verify_index(&index(2, ENTRY), State::Existing(&path)),
        Err(Error::State)
    ));
    assert!(matches!(
        verify_list(&list(2, BAN), State::Existing(&path)),
        Err(Error::State)
    ));
}

#[derive(Clone, Copy)]
enum Feed {
    Index,
    Revocations,
}

impl Feed {
    fn text(self, generated: u64) -> String {
        match self {
            Self::Index => index(generated, ENTRY),
            Self::Revocations => list(generated, BAN),
        }
    }

    fn verify(
        self,
        key: &VerifyingKey,
        bytes: &[u8],
        signature: &[u8],
        state: State<'_>,
    ) -> Result<(), Error> {
        match self {
            Self::Index => {
                market::verify(Channel::Verified, key, bytes, signature, state).map(drop)
            }
            Self::Revocations => revocation::verify(key, bytes, signature, state).map(drop),
        }
    }

    fn accept(self, text: &str, state: State<'_>) -> Result<(), Error> {
        let key = signing_key();
        let bytes = text.as_bytes();
        self.verify(
            &key.verifying_key(),
            bytes,
            &key.sign(bytes).to_bytes(),
            state,
        )
    }
}

#[test]
fn both_feeds_authenticate_exact_bytes_before_parsing_or_creating_state() {
    let signing = signing_key();
    let key = signing.verifying_key();
    let wrong = SigningKey::from_bytes(&[8; 32]).verifying_key();
    // Identity public key and identity R with scalar zero must fail strict verification.
    let mut identity = [0; 32];
    identity[0] = 1;
    let weak = VerifyingKey::from_bytes(&identity).unwrap();
    let mut forged = [0; 64];
    forged[0] = 1;
    for feed in [Feed::Index, Feed::Revocations] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state");
        let state = State::Initialize(&path);
        let original = feed.text(4);
        let bytes = original.as_bytes();
        let signature = signing.sign(bytes).to_bytes();
        let mut flipped = bytes.to_vec();
        flipped[original.find('4').unwrap()] ^= 1;
        let mut bad_signature = signature;
        bad_signature[31] ^= 1;
        for (public, input, sig) in [
            (&key, flipped.as_slice(), &signature[..]),
            (&key, bytes, &bad_signature[..]),
            (&key, bytes, &signature[..63]),
            (&wrong, bytes, &signature[..]),
            (&weak, bytes, &forged[..]),
            (&key, &[0xff][..], &signature[..]),
        ] {
            assert!(matches!(
                feed.verify(public, input, sig, state),
                Err(Error::Signature)
            ));
        }
        let invalid = &[0xff];
        assert!(matches!(
            feed.verify(&key, invalid, &signing.sign(invalid).to_bytes(), state),
            Err(Error::Encoding)
        ));
        assert!(!path.exists());
        feed.accept(&original, state).unwrap();
    }
}

#[test]
fn interrupted_temp_writes_do_not_block_initialization_or_replacement() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("state");
    let stale = dir.path().join("state.tmp.0");
    fs::write(&stale, b"partial").unwrap();
    verify_index(&index(1, ENTRY), State::Initialize(&path)).unwrap();
    #[cfg(unix)]
    let mut old = fs::File::open(&path).unwrap();
    let saved = fs::read(&path).unwrap();
    let next = index(2, ENTRY);
    verify_index(&next, State::Existing(&path)).unwrap();
    verify_index(&next, State::Existing(&path)).unwrap();

    assert_ne!(fs::read(&path).unwrap(), saved);
    assert_eq!(fs::read(&stale).unwrap(), b"partial");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // A reader holding the old file still sees the complete old checkpoint.
        let mut snapshot = Vec::new();
        io::Read::read_to_end(&mut old, &mut snapshot).unwrap();
        assert_eq!(snapshot, saved);
        for file in [&path, &dir.path().join("state.lock")] {
            assert_eq!(fs::metadata(file).unwrap().mode() & 0o777, 0o600);
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn failed_initial_write_leaves_no_checkpoint_and_can_be_retried() {
    const CHILD_PATH: &str = "ROOMIA_TEST_LIMITED_STATE_PATH";
    let text = index(1, ENTRY);
    if let Some(path) = std::env::var_os(CHILD_PATH) {
        let result = verify_index(&text, State::Initialize(Path::new(&path)));
        assert!(matches!(result, Err(Error::Io(e)) if e.kind() == io::ErrorKind::FileTooLarge));
        return;
    }

    // Limit regular file writes in just this child. Creation succeeds, but
    // the first write returns EFBIG instead of killing the test with SIGXFSZ.
    let dir = tempdir().unwrap();
    let path = dir.path().join("state");
    let child = std::process::Command::new("sh")
        .args(["-c", r#"ulimit -f 0 && trap '' XFSZ && exec "$@""#, "sh"])
        .arg(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "failed_initial_write_leaves_no_checkpoint_and_can_be_retried",
        ])
        .env(CHILD_PATH, &path)
        .output()
        .unwrap();
    assert!(child.status.success(), "{child:?}");
    assert!(dir.path().join("state.lock").exists());
    assert!(!path.exists());
    verify_index(&text, State::Initialize(&path)).unwrap();
}

#[test]
fn initialize_never_overwrites_an_existing_file() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("state");
    for contents in [b"".as_slice(), b"corrupt", &[0; 72]] {
        fs::write(&path, contents).unwrap();
        assert!(matches!(
            verify_index(&index(1, ENTRY), State::Initialize(&path)),
            Err(Error::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists
        ));
        assert_eq!(fs::read(&path).unwrap(), contents);
    }
}

#[test]
fn both_feeds_reject_rollback_and_same_counter_with_different_signed_bytes() {
    for feed in [Feed::Index, Feed::Revocations] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state");
        let state = State::Existing(&path);
        let original = feed.text(4);
        feed.accept(&original, State::Initialize(&path)).unwrap();
        let saved = fs::read(&path).unwrap();
        feed.accept(&original, state).unwrap();
        let older = feed.text(3).replace("2026", "2027");
        assert!(matches!(
            feed.accept(&older, state),
            Err(Error::Rollback {
                accepted: 4,
                received: 3
            })
        ));
        assert!(matches!(
            feed.accept(&(original.clone() + "# same fields\n"), state),
            Err(Error::Conflict(4))
        ));
        assert!(
            matches!(feed.accept(&older, State::Initialize(&path)), Err(Error::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists)
        );
        let other = SigningKey::from_bytes(&[8; 32]);
        let next = feed.text(5);
        assert!(matches!(
            feed.verify(
                &other.verifying_key(),
                next.as_bytes(),
                &other.sign(next.as_bytes()).to_bytes(),
                state
            ),
            Err(Error::State)
        ));
        assert_eq!(fs::read(&path).unwrap(), saved);
        feed.accept(&next, state).unwrap();
        assert!(matches!(
            feed.accept(&original, state),
            Err(Error::Rollback { accepted: 5, .. })
        ));
    }
}

#[test]
fn both_feeds_require_intact_state_even_for_higher_counters() {
    for feed in [Feed::Index, Feed::Revocations] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state");
        let state = State::Existing(&path);
        let new = feed.text(7);
        assert!(
            matches!(feed.accept(&new, state), Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound)
        );
        feed.accept(&feed.text(6), State::Initialize(&path))
            .unwrap();
        let good = fs::read(&path).unwrap();
        let mut trailing = good.clone();
        trailing.push(0);
        let mut invalid = vec![vec![], good[..good.len() - 1].to_vec(), trailing];
        for offset in [0, 8, good.len() - 1] {
            let mut damaged = good.clone();
            damaged[offset] ^= 1;
            invalid.push(damaged);
        }
        for damaged in invalid {
            fs::write(&path, &damaged).unwrap();
            assert!(matches!(feed.accept(&new, state), Err(Error::State)));
            assert_eq!(fs::read(&path).unwrap(), damaged);
        }
        let directory = dir.path().join("directory");
        fs::create_dir(&directory).unwrap();
        assert!(feed.accept(&new, State::Existing(&directory)).is_err());
    }
}

#[cfg(unix)]
#[test]
fn state_refuses_links_and_special_files() {
    use std::os::unix::fs::symlink;

    let dir = tempdir().unwrap();
    let path = dir.path().join("state");
    let link = dir.path().join("link");
    let new = index(1, ENTRY);
    verify_index(&index(0, ENTRY), State::Initialize(&path)).unwrap();
    let saved = fs::read(&path).unwrap();
    let lock = dir.path().join("other.lock");
    symlink(&path, &lock).unwrap();
    let other = dir.path().join("other");
    assert!(matches!(
        verify_index(&new, State::Initialize(&other)),
        Err(Error::Io(_))
    ));
    assert!(!other.exists());
    symlink(&path, &link).unwrap();
    assert!(matches!(
        verify_index(&new, State::Existing(&link)),
        Err(Error::Io(_))
    ));
    fs::hard_link(&path, dir.path().join("alias")).unwrap();
    assert!(matches!(
        verify_index(&new, State::Existing(&path)),
        Err(Error::State)
    ));
    assert_eq!(fs::read(&path).unwrap(), saved);
    #[cfg(target_os = "linux")]
    {
        use rustix::fs::{CWD, FileType, Mode, mknodat};
        let fifo = dir.path().join("fifo");
        mknodat(CWD, &fifo, FileType::Fifo, Mode::RUSR | Mode::WUSR, 0).unwrap();
        assert!(matches!(
            verify_index(&new, State::Existing(&fifo)),
            Err(Error::State)
        ));
    }
}

#[test]
fn concurrent_writers_cannot_both_publish_different_bytes_at_one_counter() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("index");
    verify_index(&index(1, ENTRY), State::Initialize(&path)).unwrap();
    let state = State::Existing(&path);
    let results = std::thread::scope(|scope| {
        let first = scope.spawn(|| verify_index(&index(2, ENTRY), state));
        let second = scope.spawn(|| verify_index(&index(2, "entries = []"), state));
        (first.join().unwrap(), second.join().unwrap())
    });
    assert!(matches!(
        results,
        (Ok(_), Err(Error::Conflict(2))) | (Err(Error::Conflict(2)), Ok(_))
    ));
}

#[test]
fn signed_schema_errors_never_advance_either_checkpoint() {
    for feed in [Feed::Index, Feed::Revocations] {
        let dir = tempdir().unwrap();
        let path = dir.path().join("state");
        feed.accept(&feed.text(1), State::Initialize(&path))
            .unwrap();
        let input = feed.text(99);
        for invalid in [
            format!("key = 'ignored'\n{input}"),
            format!("{input}typo = true\n"),
            format!("{input}id = 'duplicate'\n"),
            input.replace("99", "-1"),
            input.replace("99", "18446744073709551616"),
            input.replace(TIME, "yesterday"),
            input.replace("timestamp", "time"),
            input.split("[[").next().unwrap().to_owned(),
            "broken = [".to_owned(),
        ] {
            assert!(
                matches!(
                    feed.accept(&invalid, State::Existing(&path)),
                    Err(Error::Document(_))
                ),
                "{invalid}"
            );
        }
        feed.accept(&feed.text(2), State::Existing(&path)).unwrap();
    }
}

#[test]
fn invalid_entries_and_duplicate_ids_cannot_poison_state() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("index");
    let refuse =
        |entry: &str| verify_index(&index(9, entry), State::Initialize(&path)).unwrap_err();
    assert!(matches!(
        refuse(&ENTRY.replace("hello", "anchors")),
        Error::Id
    ));
    assert!(matches!(
        refuse(&ENTRY.replace("1.0.0", "latest")),
        Error::Version
    ));
    for url in [
        "http://example.test/repo",
        "https://example.test/",
        "https://me@example.test/repo",
        "https://example.test/repo?q",
        "https://example.test/repo#tip",
        "not a URL",
    ] {
        assert!(matches!(
            refuse(&ENTRY.replace("https://example.test/repo", url)),
            Error::Source
        ));
    }
    for commit in ["main", &"z".repeat(40), &"0".repeat(63)] {
        assert!(matches!(
            refuse(&ENTRY.replace(&"B".repeat(40), commit)),
            Error::Commit
        ));
    }
    for hash in ["", &"a".repeat(63), &"z".repeat(64)] {
        assert!(matches!(
            refuse(&ENTRY.replace(&"A".repeat(64), hash)),
            Error::Hash
        ));
    }
    assert!(matches!(
        refuse(&format!("{ENTRY}{}", ENTRY.replace("1.0.0", "2.0.0"))),
        Error::DuplicateId
    ));
    assert!(!path.exists());
}

#[test]
fn revocations_require_one_valid_target_and_a_reason() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("list");
    let refuse =
        |records: &str| verify_list(&list(9, records), State::Initialize(&path)).unwrap_err();
    for malformed in [
        format!("{BAN}module_sha256 = '{}'\n", "a".repeat(64)),
        "[[revocations]]\nreason = 'missing target'".into(),
        "[[revocations]]\nid = 'bad'".into(),
        format!("{HASH_BAN}extra = 1"),
    ] {
        assert!(matches!(refuse(&malformed), Error::Document(_)));
    }
    assert!(matches!(refuse(&BAN.replace("bad", "../x")), Error::Id));
    assert!(matches!(refuse(&format!("{BAN}{BAN}")), Error::DuplicateId));
    assert!(matches!(
        refuse(&HASH_BAN.replace(&"A".repeat(64), &"g".repeat(64))),
        Error::Hash
    ));
    assert!(matches!(
        refuse(&format!("{HASH_BAN}{}", HASH_BAN.to_ascii_lowercase())),
        Error::DuplicateHash
    ));
    for reason in [" ", "line\\nbreak"] {
        assert!(matches!(
            refuse(&BAN.replace("withdrawn", reason)),
            Error::Reason
        ));
    }
    let empty = verify_list(&list(0, "revocations = []"), State::Initialize(&path)).unwrap();
    assert_eq!(empty.generated(), 0);
    assert_eq!(empty.timestamp(), time());
}

fn time() -> DateTime<Utc> {
    TIME.parse().unwrap()
}

fn plugin(id: &str, hash: &str) -> Manifest {
    let text = format!(
        r#"schema = 1
id = "{id}"
name = "Example"
version = "1.0.0"
kind = "plugin"
description = "A test plugin."
code_license = "MIT"
api = "0.1"
platforms = ["linux"]
module = "plugin.wasm"
module_sha256 = "{hash}"

[permissions]
common = ["settings"]
dangerous = ["net"]

[permissions.net]
hosts = ["example.test"]
requests_per_minute = 10
megabytes_per_day = 2
"#
    );
    Manifest::parse(Path::new("manifest.toml"), &text).unwrap()
}

fn grant(grants: &mut Grants, plugin: &Manifest) {
    for permission in ["settings", "net"] {
        grants.grant(plugin, permission, By::App, time()).unwrap();
    }
}

#[test]
fn quarantine_stops_only_matches_preserves_data_and_blocks_reinstall_after_restart() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("revoked");
    let document = list(1, &format!("{BAN}{HASH_BAN}"));
    let bans = verify_list(&document, State::Initialize(&path)).unwrap();
    let installed = [
        plugin("hello", &"a".repeat(64)),
        plugin("bad", &"b".repeat(64)),
        plugin("safe", &"c".repeat(64)),
    ];
    let data = dir.path().join("plugin-data");
    fs::write(&data, b"keep me").unwrap();
    let mut grants = Grants::default();
    for item in &installed {
        grant(&mut grants, item);
    }
    let matches = bans.revoked(&installed);
    assert_eq!(matches.len(), 2);
    assert_eq!(matches[0].plugin().id, "hello");
    assert_eq!(matches[0].reason(), "unsafe module");
    assert_eq!(matches[1].plugin().id, "bad");
    assert_eq!(matches[1].reason(), "withdrawn");
    let mut stopped = Vec::new();
    for revoked in matches {
        revoked
            .quarantine(&mut grants, |item| {
                stopped.push(item.id.clone());
                Ok::<_, ()>(())
            })
            .unwrap();
        for permission in ["settings", "net"] {
            assert!(!grants.is_granted(revoked.plugin(), permission, time()));
        }
    }
    assert_eq!(stopped, ["hello", "bad"]);
    assert_eq!(fs::read(&data).unwrap(), b"keep me");
    assert!(grants.is_granted(&installed[2], "net", time()));
    assert!(grants.is_granted(&installed[2], "settings", time()));

    let bans = verify_list(&document, State::Existing(&path)).unwrap();
    let mut reinstall = plugin("renamed", &"A".repeat(64));
    reinstall.version = "2.0.0".into();
    grant(&mut grants, &reinstall);
    assert!(grants.is_granted(&reinstall, "net", time()));
    assert_eq!(
        bans.check(&reinstall).unwrap_err().reason(),
        "unsafe module"
    );
    assert!(bans.check(&installed[0]).is_err());
    assert!(bans.check(&plugin("hello", &"d".repeat(64))).is_ok());
    assert_eq!(
        bans.check(&plugin("bad", &"a".repeat(64)))
            .unwrap_err()
            .reason(),
        "withdrawn"
    );
    assert!(bans.check(&plugin("bad", &"d".repeat(64))).is_err());
}

#[test]
fn failed_stop_propagates_and_still_drops_only_the_matched_origins_grants() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("revoked");
    let bans = verify_list(&list(1, BAN), State::Initialize(&path)).unwrap();
    let plugin = plugin("bad", &"a".repeat(64));
    let other = format!(
        r#"["bad.url-{}".settings]
module_sha256 = "{}"
at = "{TIME}"
by = "app"
"#,
        "1".repeat(64),
        "a".repeat(64)
    );
    let mut grants = Grants::parse(Path::new("grants.toml"), &other).unwrap();
    grant(&mut grants, &plugin);
    let revoked = bans.check(&plugin).unwrap_err();
    let result = revoked.quarantine(&mut grants, |_| Err("stop failed"));
    assert_eq!(result, Err("stop failed"));
    assert_eq!(grants.revoke(&plugin, None), 0);
    assert_eq!(grants.revoke_id("bad", None), 1);
    assert!(bans.check(&plugin).is_err());
}

#[test]
fn default_lease_expires_at_three_days_and_only_the_caller_authorizes() {
    let installed = [plugin("hello", &"a".repeat(64))];
    let mut grants = Grants::default();
    grant(&mut grants, &installed[0]);
    let original = grants.clone();
    let expiry = time() + TimeDelta::days(3);
    let before = expiry - TimeDelta::nanoseconds(1);
    let valid = lease::check(&installed, &grants, before, time());
    assert!(matches!(valid, Outcome::Valid));
    assert!(valid.authorized(|_, _| panic!("unexpected prompt")));
    let expired = lease::check(&installed, &grants, expiry, before);
    assert!(!expired.authorized(|_, _| false));
    assert!(expired.authorized(|days, affected| {
        assert_eq!(days, 3);
        assert_eq!(affected.len(), 1);
        assert_eq!(affected[0].plugin.id, "hello");
        assert_eq!(affected[0].permissions, ["net"]);
        true
    }));
    assert_eq!(grants, original);
    assert!(matches!(
        lease::check(&installed, &grants, expiry, expiry),
        Outcome::Expired { .. }
    ));
    grants.renew(&installed[0], expiry).unwrap();
    assert!(matches!(
        lease::check(&installed, &grants, expiry, expiry),
        Outcome::Valid
    ));
}

#[test]
fn expired_window_uses_actual_dangerous_consent_and_the_shorter_lease() {
    let make = |id| plugin(id, &"a".repeat(64));
    let mut installed = [
        make("short"),
        make("lowered"),
        make("fresh"),
        make("common"),
        make("revoked"),
        make("changed"),
        make("wider"),
        make("none"),
    ];
    let mut grants = Grants::default();
    installed[0].lease_days = 1;
    for item in &installed[..7] {
        grant(&mut grants, item);
    }
    installed[0].lease_days = 3;
    let later = time() + TimeDelta::days(1);
    // Also exercise a lowered manifest limit with an older, longer stored lease.
    grants.renew(&installed[1], later).unwrap();
    installed[1].lease_days = 1;
    grants.revoke(&installed[3], Some("net"));
    grants.revoke(&installed[4], None);
    installed[5].module_sha256 = Some("b".repeat(64));
    installed[6]
        .permissions
        .net
        .as_mut()
        .unwrap()
        .requests_per_minute += 1;
    let now = later + TimeDelta::days(1);
    let Outcome::Expired {
        days_since_last_check,
        plugins,
    } = lease::check(&installed, &grants, now, later)
    else {
        panic!("short leases must prompt");
    };
    assert_eq!(days_since_last_check, 2);
    assert_eq!(plugins.len(), 2);
    assert_eq!(plugins[0].plugin.id, "short");
    assert_eq!(plugins[0].days_since_last_check, 2);
    assert_eq!(plugins[1].plugin.id, "lowered");
    assert_eq!(plugins[1].days_since_last_check, 1);
    let late = now + TimeDelta::days(5);
    assert!(matches!(
        lease::check(&installed[3..], &grants, late, now),
        Outcome::Valid
    ));
}

#[test]
fn backwards_clock_never_revives_or_extends_a_lease() {
    let installed = [plugin("hello", &"a".repeat(64))];
    let mut grants = Grants::default();
    grant(&mut grants, &installed[0]);
    let before_check = time() - TimeDelta::seconds(1);
    let day_one = time() + TimeDelta::days(1);
    let day_two = time() + TimeDelta::days(2);
    let day_five = time() + TimeDelta::days(5);
    for (now, seen, expected) in [
        (before_check, before_check, 0),
        (day_one, day_two, 2),
        (day_five, day_two, 5),
        (day_one, day_five, 5),
    ] {
        let Outcome::Expired {
            days_since_last_check,
            plugins,
        } = lease::check(&installed, &grants, now, seen)
        else {
            panic!("clock regression or expiry must prompt");
        };
        assert_eq!(days_since_last_check, expected);
        assert_eq!(plugins.len(), 1);
    }
}
