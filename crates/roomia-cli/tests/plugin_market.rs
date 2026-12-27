use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

use roomia_plugin::{
    market::{self, Channel, Error, State},
    revocation,
};
use tempfile::tempdir;

const ENTRY: &str = r#"[[entries]]
id = "hello"
name = "Hello World"
version = "1.0.0"
source = "https://example.com/hello"
commit = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
module_sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
"#;

fn market(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_roomia"))
        .current_dir(root)
        .env_clear()
        .env("HOME", root.join("home"))
        .args(["plugin", "market"])
        .args(args)
        .output()
        .unwrap()
}

fn keygen(root: &Path) -> Vec<u8> {
    let output = market(root, &["keygen", "--out", "key"]);
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let secret = fs::read(root.join("key")).unwrap();
    assert_eq!(secret.len(), 32);
    assert!(
        !output
            .stdout
            .windows(32)
            .any(|bytes| bytes == secret.as_slice())
    );
    let text = std::str::from_utf8(&output.stdout).unwrap();
    let hex = text.strip_suffix('\n').unwrap();
    assert_eq!(hex.len(), 64);
    assert!(
        hex.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    );
    let public: Vec<u8> = (0..64)
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
        .collect();
    assert!(secret != public);
    let read = market(root, &["pubkey", "--key", "key"]);
    assert!(read.status.success());
    assert!(read.stderr.is_empty());
    assert!(read.stdout == output.stdout);
    public
}

fn sign(root: &Path, channel: &str) -> Output {
    market(
        root,
        &[
            "sign",
            "--key",
            "key",
            "--channel",
            channel,
            "--entries",
            "in.toml",
            "--out",
            "out",
        ],
    )
}

/// `grant` replays the marker the same way, but it needs a terminal before it gets there.
#[cfg(target_os = "linux")]
#[test]
fn commands_that_write_plugin_state_stop_when_an_adoption_cannot_be_finished() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let plugins = root.join("data/roomia/plugins");
    fs::create_dir_all(&plugins).unwrap();
    let marker = plugins.join(".adopt-origin.toml");
    fs::write(&marker, "broken").unwrap();
    for args in [
        &["settings", "hello"][..],
        &["settings", "hello", "--print-defaults"],
        &["run", "hello"],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_roomia"))
            .current_dir(root)
            .env_clear()
            .env("HOME", root.join("home"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CONFIG_HOME", root.join("config"))
            .stdin(std::process::Stdio::null())
            .arg("plugin")
            .args(args)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?}");
        assert!(
            stderr.contains("finishing an interrupted plugin adoption"),
            "{args:?}: {stderr}"
        );
    }
    assert!(marker.is_file());
    assert!(!root.join("config/roomia/plugins").exists());
}

#[test]
fn keygen_prints_only_the_public_key_and_never_overwrites() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    keygen(root);
    let key = root.join("key");
    let original = fs::read(&key).unwrap();
    let again = market(root, &["keygen", "--out", "key"]);
    assert!(!again.status.success());
    assert!(again.stdout.is_empty());
    assert!(fs::read(&key).unwrap() == original);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, symlink};
        assert_eq!(fs::metadata(&key).unwrap().mode() & 0o777, 0o600);
        symlink("missing", root.join("link")).unwrap();
        let linked = market(root, &["keygen", "--out", "link"]);
        assert!(!linked.status.success());
        assert!(linked.stdout.is_empty());
        assert!(!root.join("missing").exists());
        assert!(root.join("link").is_symlink());
    }
}

#[cfg(unix)]
#[test]
fn signing_refuses_group_or_world_readable_keys() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir().unwrap();
    let root = dir.path();
    keygen(root);
    fs::write(root.join("in.toml"), ENTRY).unwrap();
    for mode in [0o640, 0o604, 0o644] {
        fs::set_permissions(root.join("key"), fs::Permissions::from_mode(mode)).unwrap();
        let output = sign(root, "verified");
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("readable by group or others"));
    }
    assert!(!root.join("out/verified.toml.sig").exists());
}

#[test]
fn separate_signing_processes_increment_only_their_channel_and_verify_exact_bytes() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let public = keygen(root);
    let key = public.as_slice().try_into().unwrap();
    fs::write(root.join("in.toml"), ENTRY).unwrap();
    for (feed, channel, generation) in [
        ("verified", Channel::Verified, 1),
        ("community", Channel::Community, 1),
        ("verified", Channel::Verified, 2),
    ] {
        let start = chrono::Utc::now();
        let output = sign(root, feed);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let dir = root.join("out");
        let counter = fs::read_to_string(dir.join(format!("{feed}.generation"))).unwrap();
        assert_eq!(counter.trim(), generation.to_string());
        let mut bytes = fs::read(dir.join(format!("{feed}.toml"))).unwrap();
        let sig = fs::read(dir.join(format!("{feed}.toml.sig"))).unwrap();
        assert_eq!(sig.len(), 64);
        let path = root.join(format!("{feed}.state"));
        let state = if generation == 1 {
            State::Initialize(&path)
        } else {
            State::Existing(&path)
        };
        let index = market::verify(channel, &key, &bytes, &sig, state).unwrap();
        assert_eq!(index.generated(), generation);
        assert!((start..=chrono::Utc::now()).contains(&index.timestamp()));
        assert_eq!(index.entries()[0].name, "Hello World");
        bytes.push(b'\n');
        assert!(matches!(
            market::verify(channel, &key, &bytes, &sig, State::Existing(&path)),
            Err(Error::Signature)
        ));
    }
}

#[test]
fn rejected_inputs_never_consume_a_generation() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    keygen(root);
    let input = root.join("in.toml");
    fs::write(&input, ENTRY).unwrap();
    for channel in ["revoked-not-supported", "other"] {
        assert!(!sign(root, channel).status.success());
    }
    // Entries are not a revocation list, so the revoked channel refuses them.
    assert!(!sign(root, "revoked").status.success());
    assert!(!root.join("out/revoked.generation").exists());
    for invalid in [
        format!("generated = 42\n{ENTRY}"),
        format!("{ENTRY}unknown = true\n"),
        format!("{ENTRY}{ENTRY}"),
        ENTRY.replace("Hello World", " trailing "),
        ENTRY.replace("1.0.0", "latest"),
        ENTRY.replace("https:", "http:"),
        ENTRY.replace(&"b".repeat(40), "main"),
        ENTRY.replace(&"a".repeat(64), "short"),
    ] {
        fs::write(&input, invalid).unwrap();
        assert!(!sign(root, "verified").status.success());
    }
    assert!(!root.join("out/verified.generation").exists());
    fs::write(&input, "entries = []").unwrap();
    assert!(sign(root, "verified").status.success());
    let counter = root.join("out/verified.generation");
    let signature = root.join("out/verified.toml.sig");
    let original = fs::read(&signature).unwrap();
    for bad in ["", "broken", "18446744073709551615"] {
        fs::write(&counter, bad).unwrap();
        assert!(!sign(root, "verified").status.success());
        assert_eq!(fs::read(&signature).unwrap(), original);
    }
}

const ID_BAN: &str = "[[revocations]]\nid = \"bad-plugin\"\nreason = \"steals tokens\"\n";
const HASH_BAN: &str = "[[revocations]]\nmodule_sha256 = \"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\"\nreason = \"known bad build\"\n";

#[test]
fn revoked_channel_signs_an_empty_list_and_both_record_kinds() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    let public = keygen(root);
    let key = public.as_slice().try_into().unwrap();
    for (input, generation) in [
        ("revocations = []\n".to_owned(), 1),
        (ID_BAN.to_owned(), 2),
        (HASH_BAN.to_owned(), 3),
        (format!("{ID_BAN}{HASH_BAN}"), 4),
    ] {
        fs::write(root.join("in.toml"), input).unwrap();
        let start = chrono::Utc::now();
        let output = sign(root, "revoked");
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let secret = fs::read(root.join("key")).unwrap();
        assert!(
            !output
                .stdout
                .windows(32)
                .chain(output.stderr.windows(32))
                .any(|bytes| bytes == secret.as_slice())
        );
        let out = root.join("out");
        let counter = fs::read_to_string(out.join("revoked.generation")).unwrap();
        assert_eq!(counter.trim(), generation.to_string());
        let mut bytes = fs::read(out.join("revoked.toml")).unwrap();
        let sig = fs::read(out.join("revoked.toml.sig")).unwrap();
        assert_eq!(sig.len(), 64);
        let path = root.join("revoked.state");
        let state = if generation == 1 {
            State::Initialize(&path)
        } else {
            State::Existing(&path)
        };
        let list = revocation::verify(&key, &bytes, &sig, state).unwrap();
        assert_eq!(list.generated(), generation);
        assert!((start..=chrono::Utc::now()).contains(&list.timestamp()));
        bytes.push(b'\n');
        assert!(matches!(
            revocation::verify(&key, &bytes, &sig, State::Existing(&path)),
            Err(Error::Signature)
        ));
    }
    // The other channels keep their own counters.
    assert!(!root.join("out/verified.generation").exists());
    assert!(!root.join("out/community.generation").exists());
}

#[test]
fn revoked_channel_refuses_ambiguous_records_and_wrong_channel_input() {
    let dir = tempdir().unwrap();
    let root = dir.path();
    keygen(root);
    let input = root.join("in.toml");
    let both = format!("{ID_BAN}module_sha256 = \"{}\"\n", "a".repeat(64));
    fs::write(&input, both).unwrap();
    let refused = sign(root, "revoked");
    assert!(!refused.status.success());
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("exactly one of id or module_sha256")
    );

    fs::write(&input, ENTRY).unwrap();
    let refused = sign(root, "revoked");
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("[[entries]]"));

    for channel in ["verified", "community"] {
        for text in [ID_BAN, "revocations = []\n"] {
            fs::write(&input, text).unwrap();
            let refused = sign(root, channel);
            assert!(!refused.status.success());
            assert!(String::from_utf8_lossy(&refused.stderr).contains("--channel revoked"));
        }
    }
    for feed in ["revoked", "verified", "community"] {
        assert!(!root.join(format!("out/{feed}.generation")).exists());
        assert!(!root.join(format!("out/{feed}.toml.sig")).exists());
    }
}

#[cfg(unix)]
#[test]
fn revoked_signing_refuses_group_or_world_readable_keys() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempdir().unwrap();
    let root = dir.path();
    keygen(root);
    fs::write(root.join("in.toml"), "revocations = []\n").unwrap();
    for mode in [0o640, 0o604, 0o644] {
        fs::set_permissions(root.join("key"), fs::Permissions::from_mode(mode)).unwrap();
        let output = sign(root, "revoked");
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("readable by group or others"));
    }
    assert!(!root.join("out/revoked.toml.sig").exists());
}
