pub use roomia_plugin_log as activity_log;

pub mod approval;
pub mod broker;
pub mod cli;
pub mod export;
pub mod grants;
pub mod install;
pub mod lease;
mod list_file;
pub mod manifest;
pub mod market;
mod net;
#[cfg(fuzzing)]
pub use net::fuzz_response;
pub mod revocation;
pub mod room_status;
mod session_log;
pub mod settings;
mod spdx;
pub mod storage;

/// Open the file at `path` to take a lock on it, created when missing and left as it is.
fn open_lock_file(path: impl AsRef<std::path::Path>) -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path)
}
