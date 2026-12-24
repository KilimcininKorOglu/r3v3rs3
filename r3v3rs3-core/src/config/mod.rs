use r3v3rs3_api::app::AppInfo;
use std::path::Path;

pub mod account;
pub mod account_rows;
pub mod acme_rows;
pub mod cache_share;
pub mod config_secrets;
pub mod file;
pub mod memory;
pub mod oidc_rows;
pub mod rate_share;
pub mod sqlite;
pub mod storage;

/// The database of the configuration and the platform in the config directory.
pub const DATABASE_FILE: &str = "r3v3rs3.db";

/// The encryption key of the stored secrets in the config directory.
pub const KEY_FILE: &str = "r3v3rs3.key";

/// The encryption key before the last rotation.
pub const KEY_FILE_OLD: &str = "r3v3rs3.key.old";

/// The new encryption key of a rotation that has not finished.
pub const KEY_FILE_NEW: &str = "r3v3rs3.key.new";

mod build_info {
    include!(concat!(env!("OUT_DIR"), "/built.rs"));
}

/// Compares the numeric parts of two versions and ignores a leading `v` and any suffix.
pub fn version_of(version: &str) -> Vec<u64> {
    version
        .trim_start_matches('v')
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|part| part.parse().ok())
        .collect()
}

/// The app info of the binary with the release `version`. The `r3v3rs3` crate passes its own
/// package version, because the library crates have a fixed one (see [`crate::release`]).
pub fn app_info(version: &'static str, config_path: &Path, log_path: &Path) -> AppInfo {
    AppInfo {
        version,
        target: build_info::TARGET,
        profile: build_info::PROFILE,
        features: &build_info::FEATURES[..],
        rustc: build_info::RUSTC_VERSION,
        config_path: config_path.to_owned(),
        log_path: log_path.to_owned(),
        platform_enabled: false,
        update_available: None,
    }
}
