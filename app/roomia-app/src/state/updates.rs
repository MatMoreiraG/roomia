//! The Settings About page's update check: core's `updates`, with this binary's build facts
//! (embedded by `build.rs`).

pub use roomia_core::updates::*;

pub const BUILD: Build = Build {
    version: env!("CARGO_PKG_VERSION"),
    tag: env!("ROOMIA_GIT_TAG"),
    commit: env!("ROOMIA_GIT_COMMIT"),
    date: env!("ROOMIA_GIT_DATE"),
};
