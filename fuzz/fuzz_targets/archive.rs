#![no_main]

use std::{
    fs,
    io::{Seek, Write},
};

use libfuzzer_sys::fuzz_target;
use roomia_plugin::install::extract_archive;

fuzz_target!(|bytes: &[u8]| {
    let root = tempfile::tempdir().unwrap();
    let mut stage = tempfile::tempdir_in(root.path()).unwrap();
    let mut input = tempfile::tempfile().unwrap();
    input.write_all(bytes).unwrap();
    input.rewind().unwrap();
    let _ = extract_archive(input, &mut stage);

    // Check for writes into the enclosing directory and inspect partial output too.
    let mut siblings = fs::read_dir(root.path()).unwrap();
    assert_eq!(siblings.next().unwrap().unwrap().path(), stage.path());
    assert!(siblings.next().is_none());

    let mut entries = 0;
    let mut size = 0;
    let mut dirs = vec![stage.path().to_owned()];
    let canonical_stage = stage.path().canonicalize().unwrap();
    while let Some(dir) = dirs.pop() {
        for item in fs::read_dir(dir).unwrap() {
            let item = item.unwrap();
            let kind = item.file_type().unwrap();
            assert!(kind.is_dir() || kind.is_file());
            let path = item.path();
            assert!(path.canonicalize().unwrap().starts_with(&canonical_stage));
            entries += 1;
            assert!(entries <= 1024);
            if kind.is_dir() {
                dirs.push(path);
            } else {
                size += item.metadata().unwrap().len();
                assert!(size <= 64 * 1024 * 1024);
            }
        }
    }
});
