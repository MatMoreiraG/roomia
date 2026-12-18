//! Release stage label shown beside the semantic version.

/// Release maturity stage for Roomia builds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Prototype,
    Alpha,
    Beta,
    Full,
}

impl Stage {
    /// Human-readable release stage label.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Prototype => "Prototype",
            Self::Alpha => "Alpha",
            Self::Beta => "Beta",
            Self::Full => "Full",
        }
    }
}

/// The release stage of this build.
pub const CURRENT: Stage = Stage::Prototype;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_labels_match_names() {
        assert_eq!(Stage::Prototype.label(), "Prototype");
        assert_eq!(Stage::Alpha.label(), "Alpha");
        assert_eq!(Stage::Beta.label(), "Beta");
        assert_eq!(Stage::Full.label(), "Full");
        assert_eq!(CURRENT, Stage::Prototype);
    }
}
