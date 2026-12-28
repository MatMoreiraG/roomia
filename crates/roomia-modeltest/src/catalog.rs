//! The problems of each edition of the test.

use anyhow::Result;

use crate::{Family, Problem};

/// The edition this build tests.
pub const EDITION: &str = "2026.1";

/// One problem of an edition, built only when it is needed.
pub struct Entry {
    /// Unique in its edition: it is the `problem` of the observations, and what tells a finished
    /// session from one still to run.
    pub id: String,
    pub family: Family,
    pub level: u8,
    pub seed: u64,
    /// The scenario the problem came from.
    pub cluster: String,
    /// Builds the problem of this level and seed. Its manifest has the edition, family, level
    /// and cluster of the entry.
    pub make: fn(level: u8, seed: u64) -> Result<Box<dyn Problem>>,
}

impl Entry {
    pub fn build(&self) -> Result<Box<dyn Problem>> {
        (self.make)(self.level, self.seed)
    }
}

/// The problems of `edition`. None yet: each one comes in when it passes its entry gate.
pub fn problems(_edition: &str) -> Vec<Entry> {
    Vec::new()
}
