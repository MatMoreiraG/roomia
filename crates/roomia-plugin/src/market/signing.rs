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
    /// Sign an entries file and publish the next generation of a channel.
    Sign {
        #[arg(long, value_name = "FILE")]
        key: PathBuf,
        #[arg(long, value_enum)]
        channel: Channel,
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
struct Input {
    entries: Vec<Entry>,
}

fn sign(key_path: &Path, channel: Channel, input: &Path, out: &Path) -> Result<()> {
    let key = read_key(key_path, true)?;
    // TOML diagnostics can quote the source. Never echo a misdirected key file.
    let mut input: Input = toml::from_str(&fs::read_to_string(input)?)
        .map_err(|_| anyhow::anyhow!("expected TOML with only marketplace entries"))?;
    validate_entries(&mut input.entries)?;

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
    let document = Document {
        channel,
        generated,
        timestamp: Utc::now(),
        entries: input.entries,
    };
    let bytes = toml::to_string(&document)?.into_bytes();
    let sig = key.sign(&bytes).to_bytes();

    // Reserve the generation durably before exposing either file. A crash may
    // skip a number, but cannot reuse it for a different signed document.
    State::write_atomic(&counter, format!("{generated}\n").as_bytes(), false)?;
    os::fs::sync_dir(out)?;
    State::write_atomic(&index, &bytes, false)?;
    os::fs::sync_dir(out)?;
    State::write_atomic(&signature, &sig, false)?;
    check_publication(out, &document, &bytes, &key.verifying_key())
}

fn check_publication(
    out: &Path,
    document: &Document,
    bytes: &[u8],
    key: &VerifyingKey,
) -> Result<()> {
    let feed = document.channel.feed();
    let signature = out.join(format!("{feed}.toml.sig"));
    let check = || -> Result<()> {
        os::fs::sync_dir(out)?;
        let published = fs::read(out.join(format!("{feed}.toml")))?;
        // Use the same verifier as market::verify, pinning this exact
        // generation and document in memory instead of trusting a prior pair.
        verify_with_checkpoint(
            document.channel,
            key,
            &published,
            &fs::read(&signature)?,
            |received| {
                if received != document.generated || published != bytes {
                    return Err(Error::State);
                }
                Ok(())
            },
        )?;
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
        assert!(check_publication(out, &document, bytes.as_bytes(), &key.verifying_key()).is_err());
        assert!(!signature.exists());
    }
}
