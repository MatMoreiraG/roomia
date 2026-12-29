use super::*;

#[derive(Default)]
pub(crate) struct Budget {
    files: usize,
    bytes: u64,
}

impl Budget {
    pub(crate) fn add(&mut self, bytes: u64) -> Result<()> {
        self.files += 1;
        ensure!(
            self.files <= MAX_FILES,
            "plugin package exceeds {MAX_FILES} entries"
        );
        ensure!(
            bytes <= MAX_BYTES - self.bytes,
            "plugin package exceeds 64 MiB"
        );
        self.bytes += bytes;
        Ok(())
    }
}

/// Extract a plain or gzip-compressed tar into an empty staging directory.
/// On error the caller can discard the staging directory and its partial contents.
pub fn extract_archive(file: File, stage: &mut TempDir) -> Result<()> {
    let stage = stage.path();
    ensure!(
        fs::read_dir(stage)?.next().is_none(),
        "plugin archive staging directory is not empty"
    );
    ensure!(
        file.metadata()?.len() <= MAX_ARCHIVE,
        "plugin archive exceeds the size limit"
    );
    let mut reader = BufReader::new(file);
    use io::BufRead;
    let gzip = reader.fill_buf()?.starts_with(&[0x1f, 0x8b]);
    let mut reader: Box<dyn Read> = if gzip {
        Box::new(MultiGzDecoder::new(reader).take(MAX_ARCHIVE + 1))
    } else {
        Box::new(reader)
    };
    let mut budget = Budget::default();
    let mut names = BTreeSet::new();
    loop {
        let mut header = [0; BLOCK];
        reader
            .read_exact(&mut header)
            .context("reading tar entry header")?;
        if header == [0; BLOCK] {
            reader
                .read_exact(&mut header)
                .context("reading tar end marker")?;
            ensure!(header == [0; BLOCK], "invalid tar end marker");
            let remaining = io::copy(&mut reader, &mut ZeroPadding)?;
            ensure!(
                remaining <= (32 * BLOCK) as u64,
                "tar end padding exceeds the size limit"
            );
            return Ok(());
        }
        ensure!(
            octal(&header[148..156])? == checksum(&header),
            "invalid tar header checksum"
        );
        let directory = match header[156] {
            0 | b'0' => false,
            b'5' => true,
            _ => bail!("tar entry is a link, extension or special file"),
        };
        let name = field(&header[..100])?;
        let prefix = if &header[257..263] == b"ustar\0" {
            field(&header[345..500])?
        } else {
            ""
        };
        let name = if prefix.is_empty() {
            name.to_owned()
        } else {
            format!("{prefix}/{name}")
        };
        let size = octal(&header[124..136])?;
        budget.add(size)?;
        let name = if directory {
            name.strip_suffix('/').unwrap_or(&name)
        } else {
            &name
        };
        if name == "." && directory {
            ensure!(
                size == 0 && names.insert(".".into()),
                "invalid tar root entry"
            );
            continue;
        }
        let name = name.strip_prefix("./").unwrap_or(name);
        let path = package_path(name)?;
        ensure!(
            names.insert(name.to_lowercase()),
            "duplicate tar entry {name:?}"
        );
        let mut parents: Vec<_> = path
            .ancestors()
            .skip(1)
            .filter(|path| !path.as_os_str().is_empty())
            .collect();
        while let Some(parent) = parents.pop() {
            let parent = stage.join(parent);
            if !parent.exists() {
                budget.add(0)?;
                fs::create_dir(parent)?;
            }
        }
        let destination = stage.join(&path);
        if directory {
            ensure!(size == 0, "tar directory contains data");
            fs::create_dir_all(destination)?;
        } else {
            let mut file = create_file(&destination)?;
            ensure!(
                io::copy(&mut reader.by_ref().take(size), &mut file)? == size,
                "truncated tar file"
            );
            reader.read_exact(&mut header[..padding(size)])?;
        }
    }
}

struct ZeroPadding;
impl Write for ZeroPadding {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.iter().any(|&byte| byte != 0) {
            return Err(io::Error::other("unexpected data after the tar end marker"));
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn field(bytes: &[u8]) -> Result<&str> {
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    ensure!(
        bytes[end..].iter().all(|&byte| byte == 0),
        "invalid tar path field"
    );
    Ok(std::str::from_utf8(&bytes[..end])?)
}

fn octal(bytes: &[u8]) -> Result<u64> {
    let text = std::str::from_utf8(bytes)?.trim_matches(['\0', ' ']);
    u64::from_str_radix(text, 8).context("invalid tar number")
}

pub(crate) fn checksum(header: &[u8; BLOCK]) -> u64 {
    header[..148]
        .iter()
        .chain(&header[156..])
        .map(|&byte| u64::from(byte))
        .sum::<u64>()
        + 8 * u64::from(b' ')
}

pub(crate) fn padding(size: u64) -> usize {
    (size.next_multiple_of(BLOCK as u64) - size) as usize
}

pub(crate) fn tar_parts(name: &str) -> Option<(&str, &str)> {
    if name.len() <= 100 {
        return Some(("", name));
    }
    name.rmatch_indices('/').find_map(|(offset, _)| {
        let (prefix, name) = (&name[..offset], &name[offset + 1..]);
        (prefix.len() <= 155 && name.len() <= 100).then_some((prefix, name))
    })
}

pub(crate) fn package_path(name: &str) -> Result<PathBuf> {
    ensure!(
        tar_parts(name).is_some()
            && name.split('/').count() <= 16
            && name.split('/').all(|part| {
                let stem = part
                    .split('.')
                    .next()
                    .unwrap_or_default()
                    .to_ascii_uppercase();
                !part.is_empty()
                    && !part.ends_with([' ', '.'])
                    && !part.contains(['\\', ':', '<', '>', '"', '|', '?', '*'])
                    && !part.chars().any(char::is_control)
                    && !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
                    && !["COM", "LPT"].iter().any(|prefix| {
                        stem.strip_prefix(prefix).is_some_and(|number| {
                            matches!(
                                number,
                                "0" | "1"
                                    | "2"
                                    | "3"
                                    | "4"
                                    | "5"
                                    | "6"
                                    | "7"
                                    | "8"
                                    | "9"
                                    | "¹"
                                    | "²"
                                    | "³"
                            )
                        })
                    })
            }),
        "invalid plugin package path {name:?}"
    );
    Ok(PathBuf::from(name))
}
