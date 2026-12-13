use std::{
    fs::{self, File},
    io::{self, Cursor, Read, Seek, Write},
    path::Path,
    sync::mpsc,
    thread,
    time::Duration,
};

use flate2::{Compression, write::GzEncoder};
use roomia_plugin::{install::extract_archive, manifest::Manifest};
use roomia_plugin_host::frames::{Call, Frame, Import, Request, Response, read_frame, write_frame};

const MANIFEST: &[u8] = include_bytes!("../../../examples/plugins/hello/manifest.toml");
const ITERATIONS: usize = 2_000;
const BLOCK: usize = 512;

#[test]
fn manifest_is_robust() {
    bounded(|| {
        let path = Path::new("manifest.toml");
        Manifest::parse_bytes(path, MANIFEST).unwrap();
        mutations(MANIFEST, 0xe41c_a057, |bytes| {
            if let Err(problems) = Manifest::parse_bytes(path, bytes) {
                assert!(!problems.is_empty());
            }
        });

        for (case, bytes, message) in [
            (
                "1 MiB string",
                format!("name = \"{}\"\n", "x".repeat(1024 * 1024)).into_bytes(),
                "64 KiB",
            ),
            (
                "deep table",
                [
                    MANIFEST,
                    format!("\n[settings.{}leaf]\n", "x.".repeat(512)).as_bytes(),
                ]
                .concat(),
                "max recursion depth",
            ),
            (
                "duplicate keys",
                [b"schema = 1\n".as_slice(), MANIFEST].concat(),
                "duplicate",
            ),
            ("invalid UTF-8", vec![0xff], "not valid UTF-8"),
        ] {
            let problems = Manifest::parse_bytes(path, &bytes)
                .err()
                .unwrap_or_else(|| panic!("{case} was accepted"));
            assert!(
                problems
                    .iter()
                    .any(|problem| problem.message.contains(message)),
                "{case}: {problems:?}"
            );
        }
    });
}

#[test]
fn frames_are_robust() {
    bounded(|| {
        exercise_frames(Request::Call(Call::Init), 0x0c90_facf);
        exercise_frames(
            Response::Import(Import::SettingsGet("greeting".into())),
            0xea8c_92cf,
        );
    });
}

fn exercise_frames<T: Frame + std::fmt::Debug + PartialEq>(sample: T, seed: u32) {
    let mut bytes = Vec::new();
    write_frame(&mut bytes, &sample).unwrap();
    assert_eq!(
        read_frame::<T>(&mut bytes.as_slice()).unwrap(),
        Some(sample)
    );
    mutations(&bytes, seed, |bytes| {
        let mut input = Cursor::new(bytes);
        if let Err(error) = read_frame::<T>(&mut input) {
            assert!(
                matches!(
                    error.kind(),
                    io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof
                ),
                "{error}"
            );
        }
        assert!(input.position() <= 4 + T::MAX_BYTES as u64);
    });

    for length in [T::MAX_BYTES as u32 + 1, u32::MAX] {
        let mut input = Cursor::new(length.to_le_bytes());
        let error = read_frame::<T>(&mut input).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(input.position(), 4);
    }
}

#[test]
fn archive_is_robust() {
    bounded(|| {
        let mut tar = Vec::new();
        tar_entry(&mut tar, "assets/greeting.txt", b'0', "", b"hello");
        end_tar(&mut tar);
        let sample = gzip(&tar);
        let root = tempfile::tempdir().unwrap();
        let mut stage = tempfile::tempdir_in(root.path()).unwrap();
        extract_archive(archive_file(&sample), &mut stage).unwrap();
        assert_eq!(
            fs::read(stage.path().join("assets/greeting.txt")).unwrap(),
            b"hello"
        );
        drop(stage);

        mutations(&sample, 0x5fb0_3b51, |bytes| {
            let mut stage = tempfile::tempdir_in(root.path()).unwrap();
            let _ = extract_archive(archive_file(bytes), &mut stage);
            assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
        });

        let outside = root.path().join("outside");
        let absolute = outside.to_string_lossy();
        let absolute = if absolute.len() <= 100 {
            absolute.as_ref()
        } else {
            "/outside"
        };
        for (path, kind, link, message) in [
            ("../outside", b'0', "", "invalid plugin package path"),
            (absolute, b'0', "", "invalid plugin package path"),
            ("link", b'2', "..", "link, extension or special file"),
        ] {
            let mut tar = Vec::new();
            tar_entry(&mut tar, path, kind, link, b"");
            if kind == b'2' {
                tar_entry(&mut tar, "link/outside", b'0', "", b"escaped");
            }
            end_tar(&mut tar);
            reject_archive(root.path(), &tar, message);
            assert!(!outside.exists());
        }

        let mut tar = Vec::new();
        for n in 0..10_000 {
            tar_entry(&mut tar, &format!("entry-{n}"), b'0', "", b"");
        }
        end_tar(&mut tar);
        reject_archive(root.path(), &tar, "exceeds 1024 entries");

        // The first two zero blocks end a valid empty tar. The rest expand
        // well past the archive cap while the compressed input stays small.
        let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
        io::copy(&mut io::repeat(0).take(70 * 1024 * 1024), &mut encoder).unwrap();
        let bomb = encoder.finish().unwrap();
        assert!(bomb.len() < 512 * 1024);
        reject_archive(root.path(), &bomb, "tar end padding exceeds the size limit");
    });
}

fn reject_archive(root: &Path, bytes: &[u8], message: &str) {
    let mut stage = tempfile::tempdir_in(root).unwrap();
    let error = extract_archive(archive_file(bytes), &mut stage).unwrap_err();
    assert!(error.to_string().contains(message), "{error:#}");
}

fn archive_file(bytes: &[u8]) -> File {
    let mut file = tempfile::tempfile().unwrap();
    file.write_all(bytes).unwrap();
    file.rewind().unwrap();
    file
}

fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(bytes).unwrap();
    encoder.finish().unwrap()
}

fn tar_entry(tar: &mut Vec<u8>, path: &str, kind: u8, link: &str, data: &[u8]) {
    let mut header = [0; BLOCK];
    assert!(path.len() <= 100 && link.len() <= 100);
    header[..path.len()].copy_from_slice(path.as_bytes());
    header[100..108].copy_from_slice(b"0000644\0");
    header[124..136].copy_from_slice(format!("{:011o}\0", data.len()).as_bytes());
    header[148..156].fill(b' ');
    header[156] = kind;
    header[157..157 + link.len()].copy_from_slice(link.as_bytes());
    header[257..265].copy_from_slice(b"ustar\x0000");
    let checksum: u32 = header.iter().map(|&byte| u32::from(byte)).sum();
    header[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
    tar.extend_from_slice(&header);
    tar.extend_from_slice(data);
    tar.resize(tar.len().next_multiple_of(BLOCK), 0);
}

fn end_tar(tar: &mut Vec<u8>) {
    tar.extend_from_slice(&[0; 2 * BLOCK]);
}

fn bounded(test: impl FnOnce() + Send + 'static) {
    let (finished, done) = mpsc::channel();
    let worker = thread::spawn(move || {
        test();
        finished.send(()).unwrap();
    });
    match done.recv_timeout(Duration::from_secs(30)) {
        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
            if let Err(panic) = worker.join() {
                std::panic::resume_unwind(panic);
            }
        }
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("parser tests exceeded 30 seconds"),
    }
}

struct Xorshift(u32);

impl Xorshift {
    fn next(&mut self) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        self.0 as usize
    }
}

fn mutations(sample: &[u8], seed: u32, mut parse: impl FnMut(&[u8])) {
    let mut random = Xorshift(seed);
    for iteration in 0..ITERATIONS {
        let mut bytes = sample.to_vec();
        let index = random.next() % bytes.len();
        match iteration % 4 {
            0 => bytes[index] ^= 1 << (random.next() % 8),
            1 => bytes.truncate(index),
            2 => {
                let end = index + 1 + random.next() % (bytes.len() - index);
                bytes.splice(end..end, sample[index..end].iter().copied());
            }
            _ => bytes.insert(index, random.next() as u8),
        }
        parse(&bytes);
    }
}
