//! Export an installed plugin package as a gzip-compressed USTAR archive.

use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::Path,
};

use anyhow::{Context, Result, ensure};
use flate2::{Compression, write::GzEncoder};
use tempfile::NamedTempFile;

use crate::{
    broker,
    install::{BLOCK, Budget, Paths, checksum, package_path, padding, read_pin, tar_parts},
};

pub fn export(paths: &Paths, id: &str, output: &Path) -> Result<()> {
    let (dir, manifest) = broker::installed(&paths.plugins, id)?;
    if manifest.module.is_some() {
        broker::verified_component(&dir, &manifest)?;
    }
    ensure!(
        read_pin(&dir, &manifest)?.is_some() || manifest.build.is_some(),
        "plugin has no pinned commit"
    );
    let parent = output
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let mut encoder = GzEncoder::new(NamedTempFile::new_in(parent)?, Compression::default());
    append_tree(&mut encoder, &dir, "", &mut Budget::default())?;
    encoder.write_all(&[0; 2 * BLOCK])?;
    let archive = encoder.finish()?;
    archive.as_file().sync_all()?;
    archive
        .persist_noclobber(output)
        .with_context(|| format!("writing {}", output.display()))?;
    Ok(())
}

fn append_tree(
    archive: &mut impl Write,
    dir: &Path,
    prefix: &str,
    budget: &mut Budget,
) -> Result<()> {
    let mut entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    for entry in entries {
        let leaf = entry.file_name();
        let leaf = leaf.to_str().context("package path is not UTF-8")?;
        let name = format!("{prefix}{leaf}");
        package_path(&name)?;
        let metadata = fs::symlink_metadata(entry.path())?;
        if metadata.is_dir() {
            budget.add(0)?;
            archive.write_all(&header(&name, b'5', 0)?)?;
            append_tree(archive, &entry.path(), &format!("{name}/"), budget)?;
        } else {
            ensure!(
                metadata.is_file(),
                "package contains a symlink or special file"
            );
            budget.add(metadata.len())?;
            archive.write_all(&header(&name, b'0', metadata.len())?)?;
            let mut file = File::open(entry.path())?.take(metadata.len() + 1);
            ensure!(
                io::copy(&mut file, archive)? == metadata.len(),
                "package changed during export"
            );
            archive.write_all(&[0; BLOCK][..padding(metadata.len())])?;
        }
    }
    Ok(())
}

pub(crate) fn header(name: &str, kind: u8, size: u64) -> Result<[u8; BLOCK]> {
    let mut header = [0; BLOCK];
    let (prefix, name) = tar_parts(name).context("package path cannot fit in a USTAR header")?;
    header[..name.len()].copy_from_slice(name.as_bytes());
    header[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    header[100..108].copy_from_slice(if kind == b'5' {
        b"0000755\0"
    } else {
        b"0000644\0"
    });
    header[108..116].copy_from_slice(b"0000000\0");
    header[116..124].copy_from_slice(b"0000000\0");
    header[124..136].copy_from_slice(format!("{size:011o}\0").as_bytes());
    header[136..148].copy_from_slice(b"00000000000\0");
    header[156] = kind;
    header[257..265].copy_from_slice(b"ustar\x0000");
    let sum = checksum(&header);
    header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    Ok(header)
}
