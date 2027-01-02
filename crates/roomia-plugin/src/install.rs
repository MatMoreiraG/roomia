//! Stage, verify and install plugin packages.

use roomia_core::platform::os::fs::FileLock as _;
use std::{
    cell::RefCell,
    collections::BTreeSet,
    ffi::OsStr,
    fs::{self, File, OpenOptions},
    io::{self, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
};

use anyhow::{Context, Result, bail, ensure};
use chrono::Utc;
use flate2::bufread::MultiGzDecoder;
use roomia_plugin_log::sha256_hex;
use tempfile::{NamedTempFile, TempDir};
use toml_edit::DocumentMut;
use url::{Host, Url};

use crate::{
    broker,
    grants::{self, By, Grants},
    list_file,
    manifest::{self, Manifest},
};

const PIN: &str = ".roomia-pin.toml";
const ADOPT_MARKER: &str = ".adopt-origin.toml";
const ADOPT_MARKER_MAX_BYTES: usize = 16 * 1024;
const ADOPT_STAGE_PREFIX: &str = ".adopt-stage-";
/// Names of the install stages, trash folders and new markers. Only a holder of the install lock
/// uses it. On macOS and Windows the config folder is the plugins folder, and there the writers of
/// grants, settings and quotas keep their own `.tmp*` files without that lock.
const LOCKED_TEMP_PREFIX: &str = ".install-tmp-";
pub(crate) const BLOCK: usize = 512;
pub(crate) const MAX_BYTES: u64 = 64 * 1024 * 1024;
pub(crate) const MAX_FILES: usize = 1024;
// Allow for headers, per-file padding, and the final padded tar record.
const MAX_ARCHIVE: u64 = MAX_BYTES + (MAX_FILES as u64 + 32) * 2 * BLOCK as u64;

mod adoption;
mod archive;
mod inspect;
mod installed;
mod package;
mod pin;
mod recovery;
mod stage;
mod watch;

pub use adoption::{Adoption, AdoptionInfo, AdoptionMoves, OriginDisplay};
pub use archive::extract_archive;
pub(crate) use archive::{Budget, checksum, package_path, padding, tar_parts};
use inspect::{InstallPlan, count_storage_records, ensure_no_state_at, inspect_install_state};
pub(crate) use installed::read_lock;
pub use installed::{
    BrokenPlugin, Listing, RemovalPlan, RemovalTarget, RevertPlan, current, install_lock,
    installed_versions, is_disabled, list, removal_plan, remove, remove_planned, revert,
    revert_plan, set_disabled,
};
use installed::{locked_temp, prune_versions};
pub use package::{InstallOutcome, Package};
pub(crate) use pin::{Pin, read_installed, read_manifest, read_pin};
use pin::{assets, check_payload, read_pin_inner, read_previous, valid_commit, write_pin};
#[cfg(test)]
use recovery::StopAfter;
use recovery::{
    AdoptMarker, AdoptPayload, cancel_adoption, execute_adoption_steps, read_adopt_marker,
    recover_adoption, recover_adoption_locked, write_adopt_marker,
};
pub use stage::set_readonly;
use stage::{
    copy_archive, copy_folder, copy_tree, create_file, download, freeze_children, make_removable,
    validate_url,
};
pub(crate) use watch::OriginWatch;

#[derive(Debug, Clone)]
pub struct Paths {
    pub plugins: PathBuf,
    pub config: PathBuf,
    pub storage: PathBuf,
}

impl Paths {
    pub fn from_roots(data: &Path, config: &Path) -> Self {
        Self {
            plugins: data.join("plugins"),
            config: config.join("plugins"),
            storage: data.join("plugin-data"),
        }
    }

    pub fn user() -> Result<Self> {
        let data = dirs::data_dir().context("could not locate the Roomia data directory")?;
        let config = dirs::config_dir().context("could not locate the Roomia config directory")?;
        Ok(Self::from_roots(
            &data.join("roomia"),
            &config.join("roomia"),
        ))
    }

    pub fn grants(&self) -> PathBuf {
        self.config.join(grants::FILE_NAME)
    }

    /// Marketplace rollback state and the last verified feeds, next to the grants.
    pub fn market(&self) -> PathBuf {
        self.config.join("market")
    }
}

#[cfg(test)]
pub(crate) mod tests;
