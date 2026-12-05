//! A small benchmark for coding agents.
//!
//! Each task is a directory under `bench/tasks` with a prompt, a starting
//! repository, a hidden check and a reference solution. The runner gives an
//! agent a temporary copy of the starting repository only, then grades the
//! result in a second copy that has the hidden check added.

pub mod agent;
pub mod check;
pub mod fsutil;
pub mod proc;
pub mod record;
pub mod report;
pub mod run;
pub mod task;
