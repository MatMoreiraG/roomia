//! Child module exercising `super::`, `super::super::`, and glob imports.

use super::beta_entry;
use super::super::alpha::alpha_fn;
use super::super::alt::*;

/// Calls parent and sibling helpers.
pub fn child_fn() {
    let _ = (beta_entry, alpha_fn, alt_helper);
}
