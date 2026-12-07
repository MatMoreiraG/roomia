//! Sample fixture crate for vault inventory tests.
//!
//! Exercises grouped imports, `pub use` re-exports, `super::` paths and `#[path]` modules.

pub mod alpha;
pub mod beta;

#[path = "custom/alt.rs"]
pub mod alt;

pub use alpha::{AlphaItem, alpha_fn};
pub use alt::AltThing as RenamedAlt;

/// Runs a sample task.
pub trait Runner {
    fn run(&self);
}

/// Top-level application type.
pub struct App;

impl Runner for App {
    fn run(&self) {}
}

/// Starts the sample application.
pub fn start() {}
