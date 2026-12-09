//! The terminal that hosts a room's leader in the roomia app.
//!
//! The crate has two halves:
//!
//! - **PTY half, no GUI types** ([`pty`], [`program`], [`emulator`], [`grid`], [`input`],
//!   [`palette`], [`reap`]): spawns a program on a pseudo-terminal, parses its output into an Alacritty grid
//!   on a reader thread, answers terminal queries, writes input on a writer thread, and turns the
//!   grid into per-row snapshots. A headless host can use it without compiling GPUI.
//! - **GPUI half** ([`element`], [`keys`], behind the default `gui` feature): a view that renders
//!   the snapshots as shaped rows and turns keys, mouse and focus into PTY input.
//!
//! The lock discipline is described in [`pty`] and [`grid`]: the reader thread holds the grid lock
//! only while it parses one chunk, PTY writes never happen under it, and the UI holds it only to
//! copy the rows that changed. Text shaping always runs after the lock is released.

pub mod emulator;
pub mod grid;
pub mod input;
pub mod palette;
pub mod program;
pub mod pty;
pub mod reap;
pub mod settings;

#[cfg(feature = "gui")]
pub mod element;
#[cfg(feature = "gui")]
pub mod keys;

/// Re-exported so hosts use the same grid types as this crate.
pub use alacritty_terminal;
pub use program::{Program, SpawnOptions};
pub use pty::{Exit, GridSize, Session, Updates};
