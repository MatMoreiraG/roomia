use crate::{
    Artifact, Manifest, Record, digest,
    records::{canonical, path},
};
use anyhow::{Result, ensure};
use std::{collections::BTreeMap, fs, io::Read, path::Path};
use tempfile::TempDir;

pub type Files = BTreeMap<String, Vec<u8>>;

pub(crate) fn inventory(files: &Files) -> Vec<Artifact> {
    files
        .iter()
        .map(|(p, data)| Artifact {
            path: p.clone(),
            bytes: data.len() as u64,
            sha256: digest(data),
        })
        .collect()
}

/// The canonical input is the sorted inventory of the visible bundle, including its prompt.
pub fn input_hash(files: &Files) -> Result<String> {
    for p in files.keys() {
        path(p)?;
    }
    Ok(digest(&canonical(&inventory(files))?))
}

pub(crate) fn materialize(files: &Files) -> Result<TempDir> {
    let dir = tempfile::tempdir()?;
    for (p, data) in files {
        path(p)?;
        let target = dir.path().join(p);
        fs::create_dir_all(target.parent().unwrap())?;
        fs::write(target, data)?;
    }
    Ok(dir)
}

/// Only call after all workspace writers have stopped. No paths into the original
/// workspace survive collection. Missing files are left for the checker to grade.
pub fn collect(root: &Path, manifest: &Manifest) -> Result<Files> {
    manifest.validate()?;
    ensure!(
        fs::symlink_metadata(root)?.is_dir(),
        "invalid workspace root"
    );
    ensure!(
        cfg!(unix),
        "isolation unavailable: cannot verify hard links"
    );
    let mut output = Files::new();
    let mut left = manifest.limits.output_bytes;
    let mut pending = Vec::new();
    for name in &manifest.write {
        let mut target = root.to_owned();
        let parts = name.trim_end_matches('/').split('/').collect::<Vec<_>>();
        for (i, part) in parts.iter().enumerate() {
            target.push(part);
            let meta = match fs::symlink_metadata(&target) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
                result => result?,
            };
            let folder = i + 1 < parts.len() || name.ends_with('/');
            if folder {
                ensure!(meta.is_dir(), "expected ordinary directory");
            }
            if i + 1 == parts.len() {
                pending.push((target.clone(), folder));
            }
        }
    }
    let mut visited = 0;
    while let Some((file, folder)) = pending.pop() {
        visited += 1;
        ensure!(visited <= 4096, "too many artifacts");
        let rel = file
            .strip_prefix(root)?
            .to_str()
            .ok_or_else(|| anyhow::anyhow!("non-UTF8 artifact"))?;
        path(rel)?;
        if folder {
            for child in fs::read_dir(file)? {
                let child = child?;
                ensure!(pending.len() + visited < 4096, "too many artifacts");
                pending.push((child.path(), child.file_type()?.is_dir()));
            }
            continue;
        }
        let meta = fs::symlink_metadata(&file)?;
        ensure!(meta.is_file(), "non-regular artifact");
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(meta.nlink() == 1, "linked artifact");
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            }
        }
        ensure!(meta.len() <= left, "oversized artifact");
        let handle = options.open(&file)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            let opened = handle.metadata()?;
            ensure!(
                opened.nlink() == 1 && opened.dev() == meta.dev() && opened.ino() == meta.ino(),
                "artifact replaced"
            );
        }
        let mut data = Vec::new();
        handle.take(left + 1).read_to_end(&mut data)?;
        ensure!(meta.len() == data.len() as u64, "artifact changed");
        left -= meta.len();
        ensure!(
            output.insert(rel.to_string(), data).is_none(),
            "overlapping output roots"
        );
    }
    Ok(output)
}
