//! Alpha module items.

/// Core item defined in alpha.
pub struct AlphaItem;

/// Variant classification for alpha.
pub enum AlphaKind {
    One,
    Two,
}

/// Helper function in alpha.
pub fn alpha_fn() {}

impl AlphaItem {
    /// Returns the item identifier.
    pub fn id(&self) -> usize {
        1
    }

    fn internal(&self) {}
}
