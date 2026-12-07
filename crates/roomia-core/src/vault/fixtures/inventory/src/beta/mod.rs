//! Beta module with grouped imports and a child submodule.

pub mod child;

use crate::{
    alpha::{AlphaItem, AlphaKind},
    alt::AltThing,
};

/// Entry point using items from alpha and alt.
pub fn beta_entry(_a: AlphaItem, _k: AlphaKind, _t: AltThing) {}
