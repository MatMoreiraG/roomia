//! Server-side signing. Keep the key and publication directory private.

use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use chrono::Utc;
use ed25519_dalek::{Signer, SigningKey, VerifyingKey};
use roomia_core::platform::os;
use serde::Deserialize;
use zeroize::Zeroizing;

use super::{Channel, Document, Entry, Error, State, validate_entries, verify_with_checkpoint};
use crate::revocation;

/// What the signer can publish. `Revoked` exists only here: `market::Channel`
/// is the set of feeds an index client accepts, and the revocation list is
/// not an index, so the client enum stays as it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum SignChannel {
    Verified,
    Community,
    Revoked,
}

impl SignChannel {
    fn feed(self) -> &'static str {
        match self {
            Self::Verified => Channel::Verified.feed(),
            Self::Community => Channel::Community.feed(),
            Self::Revoked => "revoked",
        }
    }

    fn index(self) -> Option<Channel> {
        match self {
            Self::Verified => Some(Channel::Verified),
            Self::Community => Some(Channel::Community),
            Self::Revoked => None,
        }
    }

    /// Verify with the client's own verifier. `accept` sees the signed counter.
    fn verify(
        self,
        key: &VerifyingKey,
        bytes: &[u8],
        signature: &[u8],
        accept: impl FnOnce(u64) -> Result<(), Error>,
    ) -> Result<(), Error> {
        match self.index() {
            Some(channel) => {
                verify_with_checkpoint(channel, key, bytes, signature, accept).map(drop)
            }
            None => revocation::verify_with_checkpoint(key, bytes, signature, accept).map(drop),
        }
    }
}

#[derive(clap::Subcommand)]
pub enum Command {
    /// Create a new private key file and print the public key.
    Keygen {
        #[arg(long, value_name = "FILE")]
        out: PathBuf,
    },
    /// Print the public key for a private key file.
    Pubkey {
        #[arg(long, value_name = "FILE")]
        key: PathBuf,
    },
    /// Sign an input file and publish the next generation of a channel.
    ///
    /// verified and community take [[entries]] (or `entries = []`); revoked
    /// takes [[revocations]] (or `revocations = []`).
    Sign {
        #[arg(long, value_name = "FILE")]
        key: PathBuf,
        #[arg(long, value_enum)]
        channel: SignChannel,
        #[arg(long, value_name = "IN.toml")]
        entries: PathBuf,
        #[arg(long, value_name = "DIR")]
        out: PathBuf,
    },
    /// Fetch and verify the signed marketplace indexes and the revocation list.
    Refresh {
        /// Index base URL; the feeds are at BASE/plugins/. Defaults to https://roomia.dev.
        #[arg(long, value_name = "URL")]
        base: Option<String>,
    },
    /// List the cached marketplace entries.
    List {
        #[arg(long, value_enum)]
        channel: Option<Channel>,
    },
}

impl Command {
    pub fn execute(self) -> Result<()> {
        let public = match self {
            Self::Keygen { out } => generate(&out)?,
            Self::Pubkey { key } => read_key(&key, false)?.verifying_key(),
            Self::Refresh { base } => return crate::cli::market_refresh(base.as_deref()),
            Self::List { channel } => return crate::cli::market_list(channel),
            Self::Sign {
                key,
                channel,
                entries,
                out,
            } => {
                return sign(&key, channel, &entries, &out);
            }
        };
        let mut stdout = io::stdout().lock();
        for byte in public.as_bytes() {
            write!(stdout, "{byte:02x}")?;
        }
        writeln!(stdout)?;
        Ok(())
    }
}

fn generate(path: &Path) -> Result<VerifyingKey> {
    let mut seed = Zeroizing::new([0u8; 32]);
    os::random::fill(&mut *seed)?;
    let mut file = State::options()
        .create_new(true)
        .open(path)
        .context("cannot create a new signing key file")?;
    if let Err(error) = file.write_all(&*seed).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(path);
        return Err(error.into());
    }
    Ok(SigningKey::from_bytes(&seed).verifying_key())
}

fn read_key(path: &Path, signing: bool) -> Result<SigningKey> {
    let mut file = State::options()
        .write(false)
        .open(path)
        .context("cannot open signing key")?;
    let metadata = State::validate_file(&file).context("expected a regular signing key file")?;
    #[cfg(unix)]
    if signing {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            metadata.mode() & 0o044 == 0,
            "signing key is readable by group or others"
        );
    }
    #[cfg(not(unix))]
    let _ = signing;
    ensure!(
        metadata.len() == 32,
        "expected a 32-byte Ed25519 signing key"
    );
    let mut seed = Zeroizing::new([0u8; 32]);
    file.read_exact(&mut *seed)?;
    Ok(SigningKey::from_bytes(&seed))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EntriesInput {
    entries: Vec<Entry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevocationsInput {
    revocations: Vec<revocation::Record>,
}

/// A validated input file, ready to receive `generated` and `timestamp`.
enum Payload {
    Entries(Channel, Vec<Entry>),
    Revocations(Vec<revocation::Record>),
}

impl Payload {
    fn parse(channel: SignChannel, text: &str) -> Result<Self> {
        // TOML diagnostics can quote the source. Never echo a misdirected key
        // file: every message here is fixed text.
        let revoked = channel == SignChannel::Revoked;
        if let Ok(table) = toml::from_str::<toml::Table>(text) {
            if revoked && table.contains_key("entries") {
                anyhow::bail!(
                    "input has [[entries]], which is for the verified and community channels; \
                     the revoked channel takes [[revocations]] or `revocations = []`"
                );
            }
            if !revoked && table.contains_key("revocations") {
                anyhow::bail!(
                    "input has [[revocations]], which is only for --channel revoked; \
                     the {} channel takes [[entries]] or `entries = []`",
                    channel.feed()
                );
            }
        }
        match channel.index() {
            Some(index) => {
                let mut input: EntriesInput = toml::from_str(text)
                    .map_err(|_| anyhow::anyhow!("expected TOML with only marketplace entries"))?;
                validate_entries(&mut input.entries)?;
                Ok(Self::Entries(index, input.entries))
            }
            None => {
                let mut input: RevocationsInput = toml::from_str(text).map_err(|_| {
                    anyhow::anyhow!(
                        "expected TOML with only [[revocations]] records, each with a reason \
                         and exactly one of id or module_sha256"
                    )
                })?;
                revocation::validate(&mut input.revocations)?;
                Ok(Self::Revocations(input.revocations))
            }
        }
    }

    fn render(self, generated: u64, timestamp: chrono::DateTime<Utc>) -> Result<Vec<u8>> {
        Ok(match self {
            Self::Entries(channel, entries) => toml::to_string(&Document {
                channel,
                generated,
                timestamp,
                entries,
            })?,
            Self::Revocations(revocations) => toml::to_string(&revocation::Document {
                generated,
                timestamp,
                revocations,
            })?,
        }
        .into_bytes())
    }
}

fn sign(key_path: &Path, channel: SignChannel, input: &Path, out: &Path) -> Result<()> {
    let key = read_key(key_path, true)?;
    let payload = Payload::parse(channel, &fs::read_to_string(input)?)?;

    fs::create_dir_all(out)?;
    let feed = channel.feed();
    let counter = out.join(format!("{feed}.generation"));
    let index = out.join(format!("{feed}.toml"));
    let signature = out.join(format!("{feed}.toml.sig"));
    let _lock = State::open_locked(&counter)?;
    let secret = os::fs::path_key(key_path, false)?;
    for path in [&counter, &index, &signature] {
        match os::fs::path_key(path, false) {
            Ok(id) => ensure!(id != secret, "output would overwrite the signing key"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }

    let generated = next_generation(&counter, &index, &signature)?;
    let bytes = payload.render(generated, Utc::now())?;
    let sig = key.sign(&bytes).to_bytes();

    // Reserve the generation durably before exposing either file. A crash may
    // skip a number, but cannot reuse it for a different signed document.
    State::write_atomic(&counter, format!("{generated}\n").as_bytes(), false)?;
    os::fs::sync_dir(out)?;
    State::write_atomic(&index, &bytes, false)?;
    os::fs::sync_dir(out)?;
    State::write_atomic(&signature, &sig, false)?;
    check_publication(out, channel, generated, &bytes, &key.verifying_key())
}

fn check_publication(
    out: &Path,
    channel: SignChannel,
    generated: u64,
    bytes: &[u8],
    key: &VerifyingKey,
) -> Result<()> {
    let feed = channel.feed();
    let signature = out.join(format!("{feed}.toml.sig"));
    let check = || -> Result<()> {
        os::fs::sync_dir(out)?;
        let published = fs::read(out.join(format!("{feed}.toml")))?;
        // Use the same verifier as the client (market::verify or
        // revocation::verify), pinning this exact generation and document in
        // memory instead of trusting a prior pair.
        channel.verify(key, &published, &fs::read(&signature)?, |received| {
            if received != generated || published != bytes {
                return Err(Error::State);
            }
            Ok(())
        })?;
        Ok(())
    };
    if let Err(error) = check() {
        match fs::remove_file(&signature) {
            Ok(()) => os::fs::sync_dir(out)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => {
                return Err(error.context(format!("could not remove unverified signature: {e}")));
            }
        }
        return Err(error);
    }
    Ok(())
}

// Called under the channel lock. Never start over if a publication survives.
fn next_generation(counter: &Path, index: &Path, signature: &Path) -> Result<u64> {
    let previous = match State::options().write(false).open(counter) {
        Ok(mut file) => {
            ensure!(
                State::validate_file(&file)?.len() <= 21,
                "invalid generation"
            );
            let mut text = String::new();
            file.read_to_string(&mut text)?;
            text.trim_end()
                .parse::<u64>()
                .context("invalid generation")?
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            ensure!(
                !index.try_exists()? && !signature.try_exists()?,
                "missing generation for existing index"
            );
            State::write_atomic(counter, b"0\n", true)?;
            0
        }
        Err(e) => return Err(e.into()),
    };
    previous.checked_add(1).context("generation overflow")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readback_withdraws_a_valid_signature_for_unexpected_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        let key = SigningKey::from_bytes(&[7; 32]);
        let document = Document {
            channel: Channel::Community,
            generated: 2,
            timestamp: Utc::now(),
            entries: vec![],
        };
        let bytes = toml::to_string(&document).unwrap();
        let other = format!("{bytes}\n");
        let signature = out.join("community.toml.sig");
        fs::write(out.join("community.toml"), &other).unwrap();
        fs::write(&signature, key.sign(other.as_bytes()).to_bytes()).unwrap();
        let check = check_publication(
            out,
            SignChannel::Community,
            2,
            bytes.as_bytes(),
            &key.verifying_key(),
        );
        assert!(check.is_err());
        assert!(!signature.exists());
    }

    #[test]
    fn readback_withdraws_a_valid_revocation_signature_for_unexpected_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path();
        let key = SigningKey::from_bytes(&[7; 32]);
        let document = revocation::Document {
            generated: 2,
            timestamp: Utc::now(),
            revocations: vec![],
        };
        let bytes = toml::to_string(&document).unwrap();
        let other = format!("{bytes}\n");
        let signature = out.join("revoked.toml.sig");
        fs::write(out.join("revoked.toml"), &other).unwrap();
        fs::write(&signature, key.sign(other.as_bytes()).to_bytes()).unwrap();
        let check = check_publication(
            out,
            SignChannel::Revoked,
            2,
            bytes.as_bytes(),
            &key.verifying_key(),
        );
        assert!(check.is_err());
        assert!(!signature.exists());
    }

    const ID_RECORD: &str = "[[revocations]]\nid = \"bad-plugin\"\nreason = \"steals tokens\"\n";
    const HASH_RECORD: &str = "[[revocations]]\nmodule_sha256 = \"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\"\nreason = \"known bad build\"\n";
    const ENTRY: &str = "[[entries]]\nid = \"hello\"\nname = \"Hello\"\nversion = \"1.0.0\"\nsource = \"https://example.com/hello\"\ncommit = \"bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\"\nmodule_sha256 = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\n";

    struct Fixture {
        dir: tempfile::TempDir,
        public: VerifyingKey,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let public = generate(&dir.path().join("key")).unwrap();
            Self { dir, public }
        }

        fn sign(&self, channel: SignChannel, input: &str) -> Result<()> {
            let path = self.dir.path().join("in.toml");
            fs::write(&path, input).unwrap();
            sign(
                &self.dir.path().join("key"),
                channel,
                &path,
                &self.dir.path().join("out"),
            )
        }

        fn out(&self, name: &str) -> PathBuf {
            self.dir.path().join("out").join(name)
        }

        fn counter(&self, feed: &str) -> String {
            fs::read_to_string(self.out(&format!("{feed}.generation"))).unwrap()
        }

        /// Read the published pair back through the client's verifier.
        fn published(&self, state: &str) -> revocation::Revocations {
            let bytes = fs::read(self.out("revoked.toml")).unwrap();
            let sig = fs::read(self.out("revoked.toml.sig")).unwrap();
            assert_eq!(sig.len(), 64);
            let state = self.dir.path().join(state);
            revocation::verify(&self.public, &bytes, &sig, State::Initialize(&state)).unwrap()
        }
    }

    #[test]
    fn empty_revocation_list_signs_and_verifies() {
        let fixture = Fixture::new();
        let start = Utc::now();
        fixture
            .sign(SignChannel::Revoked, "revocations = []\n")
            .unwrap();
        let text = fs::read_to_string(fixture.out("revoked.toml")).unwrap();
        assert!(text.contains("revocations = []"), "{text}");
        let list = fixture.published("state");
        assert_eq!(list.generated(), 1);
        assert!((start..=Utc::now()).contains(&list.timestamp()));
        assert_eq!(fixture.counter("revoked").trim(), "1");
    }

    #[test]
    fn id_and_module_records_each_sign_and_verify() {
        for (record, needle) in [
            (ID_RECORD, "id = \"bad-plugin\"".to_owned()),
            (
                HASH_RECORD,
                format!("module_sha256 = \"{}\"", "a".repeat(64)),
            ),
        ] {
            let fixture = Fixture::new();
            fixture.sign(SignChannel::Revoked, record).unwrap();
            // The signer lowercases a hash, as the verifier would.
            let text = fs::read_to_string(fixture.out("revoked.toml")).unwrap();
            assert!(text.contains(&needle), "{text}");
            assert_eq!(fixture.published("state").generated(), 1);
        }
        let fixture = Fixture::new();
        fixture
            .sign(SignChannel::Revoked, &format!("{ID_RECORD}{HASH_RECORD}"))
            .unwrap();
        fixture.published("state");
    }

    #[test]
    fn a_record_with_both_id_and_module_is_refused_without_consuming_a_generation() {
        let fixture = Fixture::new();
        let both = format!("{ID_RECORD}module_sha256 = \"{}\"\n", "a".repeat(64));
        let error = fixture.sign(SignChannel::Revoked, &both).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("exactly one of id or module_sha256"),
            "{error}"
        );
        for invalid in [
            "[[revocations]]\nreason = \"no target\"\n".to_owned(),
            "[[revocations]]\nid = \"bad-plugin\"\n".to_owned(),
            "[[revocations]]\nid = \"bad-plugin\"\nreason = \"  \"\n".to_owned(),
            "[[revocations]]\nid = \"Not Valid\"\nreason = \"x\"\n".to_owned(),
            format!("{ID_RECORD}{ID_RECORD}"),
            format!("generated = 9\n{ID_RECORD}"),
        ] {
            assert!(fixture.sign(SignChannel::Revoked, &invalid).is_err());
        }
        assert!(!fixture.out("revoked.generation").exists());
        assert!(!fixture.out("revoked.toml").exists());
        assert!(!fixture.out("revoked.toml.sig").exists());
    }

    #[test]
    fn the_revocation_counter_advances_and_is_independent() {
        let fixture = Fixture::new();
        fixture
            .sign(SignChannel::Verified, "entries = []\n")
            .unwrap();
        for expected in 1..=3u64 {
            fixture
                .sign(SignChannel::Revoked, "revocations = []\n")
                .unwrap();
            assert_eq!(fixture.counter("revoked").trim(), expected.to_string());
            let state = format!("state{expected}");
            assert_eq!(fixture.published(&state).generated(), expected);
        }
        assert_eq!(fixture.counter("verified").trim(), "1");
    }

    #[test]
    fn input_for_the_wrong_channel_is_refused_both_ways() {
        let fixture = Fixture::new();
        for input in [ENTRY, "entries = []\n"] {
            let error = fixture.sign(SignChannel::Revoked, input).unwrap_err();
            assert!(error.to_string().contains("[[entries]]"), "{error}");
        }
        for channel in [SignChannel::Verified, SignChannel::Community] {
            for input in [ID_RECORD, "revocations = []\n"] {
                let error = fixture.sign(channel, input).unwrap_err();
                assert!(error.to_string().contains("--channel revoked"), "{error}");
            }
        }
        for feed in ["verified", "community", "revoked"] {
            assert!(!fixture.out(&format!("{feed}.generation")).exists());
        }
    }
}
