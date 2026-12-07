//! Module loaded from a non-standard file via `#[path = "custom/alt.rs"]`.

/// Type declared in the `#[path]` module.
pub struct AltThing;

/// Function declared in the `#[path]` module.
pub fn alt_helper() {}
