use super::*;
use crate::{export, grants::tests::MANIFEST};
use roomia_plugin_log::sha256_hex;

const MODULE: &[u8] = b"test component bytes";
pub(crate) const COMMIT: &str = "1234567890123456789012345678901234567890";

pub(crate) fn folder() -> Result<TempDir> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("plugin.wasm"), MODULE)?;
    fs::write(
        dir.path().join(manifest::FILE_NAME),
        format!(
            "{}\n[build]\nrev = \"{COMMIT}\"\ntoolchain = '1.93.0'\ntarget = 'wasm32-unknown-unknown'\ncommand = 'cargo build'\noutput = 'plugin.wasm'\n[data]\nfiles = ['assets/greeting.txt']\n",
            MANIFEST.replace(&"a".repeat(64), &sha256_hex(MODULE)),
        ),
    )?;
    fs::create_dir(dir.path().join("assets"))?;
    fs::write(dir.path().join("assets/greeting.txt"), "hello")?;
    fs::write(dir.path().join("developer-notes.txt"), "not packaged")?;
    Ok(dir)
}

pub(crate) fn archive(source: &Path) -> Result<NamedTempFile> {
    let temp = tempfile::tempdir()?;
    let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
    Package::open(source.as_os_str())?
        .install(&paths, By::Terminal, &[])?
        .installed_path()
        .unwrap();
    let path = temp.path().join("hello.tar.gz");
    export::export(&paths, "hello", &path)?;
    let mut copy = NamedTempFile::new()?;
    io::copy(&mut File::open(path)?, &mut copy)?;
    remove(&paths, "hello")?;
    Ok(copy)
}

pub(crate) fn folder_with(
    version: &str,
    module: &[u8],
    commit: &str,
    authors: Option<&[&str]>,
) -> Result<TempDir> {
    let dir = tempfile::tempdir()?;
    fs::write(dir.path().join("plugin.wasm"), module)?;
    let mut text = MANIFEST
        .replace("version = \"0.1.0\"", &format!("version = \"{version}\""))
        .replace(
            "common = [\"settings\", \"timer\"]",
            "common = [\"settings\", \"storage\", \"timer\"]",
        )
        .replace(&"a".repeat(64), &sha256_hex(module));
    if let Some(authors) = authors {
        let list = authors
            .iter()
            .map(|author| format!("{author:?}"))
            .collect::<Vec<_>>()
            .join(", ");
        text = text.replace("schema = 1", &format!("schema = 1\nauthors = [{list}]"));
    }
    fs::write(
        dir.path().join(manifest::FILE_NAME),
        format!(
            "{text}\n[settings]\ninterval = 60\n[build]\nrev = \"{commit}\"\ntoolchain = '1.93.0'\ntarget = 'wasm32-unknown-unknown'\ncommand = 'cargo build'\noutput = 'plugin.wasm'\n[data]\nfiles = ['assets/greeting.txt']\n"
        ),
    )?;
    fs::create_dir(dir.path().join("assets"))?;
    fs::write(dir.path().join("assets/greeting.txt"), "hello")?;
    Ok(dir)
}
/// `hello` with an adoption that stopped after its storage was renamed: the marker is on
/// disk and the old version is still the installed one.
pub(crate) struct Interrupted {
    pub(crate) paths: Paths,
    pub(crate) old_key: String,
    pub(crate) new_key: String,
    _dirs: [TempDir; 3],
}

pub(crate) fn interrupted_adoption() -> Result<Interrupted> {
    let first = folder_with("0.1.0", MODULE, COMMIT, Some(&["Alice"]))?;
    let second = folder_with("0.2.0", MODULE, COMMIT, Some(&["Alice"]))?;
    let temp = tempfile::tempdir()?;
    let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
    Package::open(first.path().as_os_str())?
        .install(&paths, By::Terminal, &[])?
        .installed_path()
        .unwrap();
    let (_, old) = broker::installed(&paths.plugins, "hello")?;
    crate::storage::Storage::new(&paths.storage, &old)
        .unwrap()
        .set("k", b"v")
        .unwrap();
    let outcome = Package::open(second.path().as_os_str())?.install(&paths, By::Terminal, &[])?;
    let InstallOutcome::NeedsAdoption(adoption) = outcome else {
        bail!("expected adoption request");
    };
    let new_key = adoption.info().new_key.clone();
    adoption.adopt_with_permissions_inner(
        &paths,
        By::Terminal,
        &["settings".into()],
        Some(StopAfter::StorageRename),
    )?;
    ensure!(
        paths.plugins.join(ADOPT_MARKER).is_file(),
        "the adoption left no marker"
    );
    Ok(Interrupted {
        paths,
        old_key: old.state_key().into_owned(),
        new_key,
        _dirs: [first, second, temp],
    })
}

/// Rewrite the manifest in `dir` to ask for plugin secrets, as an earlier Roomia allowed.
pub(crate) fn ask_for_secrets(dir: &Path) -> Result<()> {
    let path = dir.join(manifest::FILE_NAME);
    let text = fs::read_to_string(&path)?;
    let with = text.replace(
        "common = [\"settings\", \"storage\", \"timer\"]",
        "common = [\"settings\", \"storage\", \"timer\", \"secrets\"]",
    );
    ensure!(with != text, "test manifest has no common permission list");
    set_readonly(&path, false)?;
    fs::write(
        &path,
        format!("{with}\n[secrets.names]\napi_key = 'API key'\n"),
    )?;
    Ok(())
}

/// `hello` as an earlier Roomia left it: installed, asking for secrets and granted them,
/// with a storage record and a settings file. Returns the temporary root and the paths.
pub(crate) fn installed_with_secrets() -> Result<(TempDir, Paths)> {
    let source = folder_with("0.1.0", MODULE, COMMIT, Some(&["Alice"]))?;
    let temp = tempfile::tempdir()?;
    let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
    Package::open(source.path().as_os_str())?
        .install(&paths, By::Terminal, &[])?
        .installed_path()
        .unwrap();
    let (dir, manifest) = broker::installed(&paths.plugins, "hello")?;
    crate::storage::Storage::new(&paths.storage, &manifest)
        .unwrap()
        .set("k", b"v")
        .unwrap();
    fs::write(
        crate::settings::prepare(&paths.config, &manifest)?,
        "interval = 21\n",
    )?;
    ask_for_secrets(&dir)?;
    let grants = fs::read_to_string(paths.grants())?;
    fs::write(
        paths.grants(),
        format!(
            "{grants}\n[\"{}\".secrets]\nscope = {{ names = {{ api_key = \"API key\" }} }}\n\
             module_sha256 = \"{}\"\nat = \"2026-12-12T10:04:00Z\"\nby = \"terminal\"\n",
            manifest.state_key(),
            sha256_hex(MODULE),
        ),
    )?;
    Ok((temp, paths))
}

fn snapshot_tree(root: &Path) -> Result<std::collections::BTreeMap<PathBuf, Option<Vec<u8>>>> {
    fn walk(
        base: &Path,
        dir: &Path,
        out: &mut std::collections::BTreeMap<PathBuf, Option<Vec<u8>>>,
    ) -> Result<()> {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            let rel = path.strip_prefix(base)?.to_path_buf();
            if entry.file_type()?.is_dir() {
                out.insert(rel, None);
                walk(base, &path, out)?;
            } else {
                out.insert(rel, Some(fs::read(&path)?));
            }
        }
        Ok(())
    }
    let mut out = std::collections::BTreeMap::new();
    walk(root, root, &mut out)?;
    Ok(out)
}

/// `hello` installed with a storage record and a settings file, and a second origin of it
/// that is not installed yet.
struct Installed {
    _temp: TempDir,
    paths: Paths,
    second: TempDir,
    old_key: String,
    _first: TempDir,
}

fn installed_with_state() -> Result<Installed> {
    let first = folder_with("0.1.0", MODULE, COMMIT, Some(&["Alice"]))?;
    let second = folder_with("0.2.0", MODULE, COMMIT, Some(&["Alice"]))?;
    let temp = tempfile::tempdir()?;
    let paths = Paths::from_roots(&temp.path().join("data"), &temp.path().join("config"));
    Package::open(first.path().as_os_str())?
        .install(&paths, By::Terminal, &[])?
        .installed_path()
        .unwrap();
    let (_, old) = broker::installed(&paths.plugins, "hello")?;
    let old_key = old.state_key().into_owned();
    crate::storage::Storage::new(&paths.storage, &old)
        .unwrap()
        .set("k", b"v")
        .unwrap();
    fs::write(
        crate::settings::prepare(&paths.config, &old)?,
        "interval = 21\n",
    )?;
    Ok(Installed {
        _temp: temp,
        paths,
        second,
        old_key,
        _first: first,
    })
}

mod adoption;
mod package;
mod recovery;
mod watch;
