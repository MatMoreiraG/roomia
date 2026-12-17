//! Marketplace public keys compiled into this build.

/// Ed25519 public keys that may sign the marketplace feeds, as raw 32-byte values.
///
/// This list is empty until the real key exists. The key is generated on the signing
/// server (`roomia plugin market keygen`), and only its public half, printed by
/// `roomia plugin market pubkey`, is added here in a reviewed commit. While the list is
/// empty, `market::client::refresh` refuses to run with "no marketplace key is pinned in
/// this build". The app and the CLI use this list and never read a key from a setting,
/// an environment variable or a file.
pub const PINNED_KEYS: &[[u8; 32]] = &[];
