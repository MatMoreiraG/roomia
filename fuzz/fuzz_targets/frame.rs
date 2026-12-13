#![no_main]

use std::io::{Cursor, ErrorKind};

use libfuzzer_sys::fuzz_target;
use roomia_plugin_host::frames::{Frame, Request, Response, read_frame};

fn decode<T: Frame>(bytes: &[u8]) {
    let mut input = Cursor::new(bytes);
    let result = read_frame::<T>(&mut input);
    assert!(input.position() <= 4 + T::MAX_BYTES as u64);
    if let Some(header) = bytes.first_chunk::<4>() {
        let size = u32::from_le_bytes(*header) as usize;
        if size > T::MAX_BYTES {
            assert_eq!(input.position(), 4);
            assert!(matches!(result, Err(error) if error.kind() == ErrorKind::InvalidData));
        }
    }
}

fuzz_target!(|bytes: &[u8]| {
    decode::<Request>(bytes);
    decode::<Response>(bytes);
});
