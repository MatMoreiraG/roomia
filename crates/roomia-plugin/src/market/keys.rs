//! Marketplace public keys compiled into this build.

/// Ed25519 public keys that may sign the marketplace feeds, as raw 32-byte values.
///
/// The private half lives only on the signing server. Add a new key here in a reviewed
/// commit and keep the old one until the feeds are re-signed. The app and the CLI use this
/// list and never read a key from a setting, an environment variable or a file. While the
/// list is empty, `market::client::refresh` refuses to run with "no marketplace key is
/// pinned in this build".
pub const PINNED_KEYS: &[[u8; 32]] = &[[
    0xbc, 0x6c, 0x03, 0xe7, 0xeb, 0xd3, 0xb3, 0xb0, 0x31, 0x88, 0x62, 0xc1, 0x5b, 0x53, 0x71, 0xba,
    0xae, 0xcc, 0x15, 0x1a, 0xea, 0x51, 0x0a, 0x0c, 0xae, 0x96, 0x9a, 0x76, 0x6b, 0xcd, 0xa0, 0xed,
]];
