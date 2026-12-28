//! ferment-core: everything behind the `fm` command line.

pub mod api;
pub mod config;
pub mod http;
pub mod index;
pub mod jws;
pub mod store;
pub mod ui;
pub mod version;

/// Build the multi-threaded runtime used by network commands. Read-only
/// commands never create it, which keeps their start-up time near zero.
pub fn runtime() -> anyhow::Result<tokio::runtime::Runtime> {
    use anyhow::Context as _;
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("start the async runtime")
}

/// Lower-case hexadecimal, as Homebrew writes checksums and cache keys.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// The SHA-256 of `data` in lower-case hexadecimal.
pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::Digest as _;
    hex(&sha2::Sha256::digest(data))
}
pub mod advisories;
pub mod attestation;
pub mod build;
pub mod ca_bundle;
pub mod cask;
pub mod cellar;
pub mod completions;
pub mod download;
pub mod git;
mod info_dir;
pub mod install;
pub mod interrupt;
pub mod keg_store;
pub mod link;
pub mod outdated;
pub mod partial;
pub mod post_install;
mod post_install_actions;
pub mod process;
pub mod progress;
pub mod query;
pub mod receipt;
pub mod relocate;
pub mod services;
pub mod source;
pub mod tap;
pub mod trust;
pub mod unpack;
