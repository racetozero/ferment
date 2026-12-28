//! The HTTP clients.
//!
//! TLS uses rustls with `rustls-platform-verifier`, which asks the operating
//! system to verify certificates. That trusts roots installed by an MDM
//! profile or a corporate proxy such as Netskope or Zscaler. Extra PEM bundles
//! named by the usual environment variables are merged on top, for proxies that
//! publish their root only as a file. git, which has its own TLS stack, gets
//! the same certificates through [`git_command`].

use anyhow::{Context as _, Result};
use std::time::Duration;

/// Environment variables that commonly name an extra CA bundle in corporate
/// setups. Every readable bundle is merged into the OS trust store.
const EXTRA_CA_ENV: [&str; 5] = [
    "HOMEBREW_CA_CERTIFICATES",
    "SSL_CERT_FILE",
    "CURL_CA_BUNDLE",
    "REQUESTS_CA_BUNDLE",
    "NODE_EXTRA_CA_CERTS",
];

pub const USER_AGENT: &str = concat!("ferment/", env!("CARGO_PKG_VERSION"));

/// The readable extra CA bundles named by [`EXTRA_CA_ENV`], with the
/// variable that names each.
fn extra_ca_bundles() -> Vec<(&'static str, std::ffi::OsString, Vec<u8>)> {
    EXTRA_CA_ENV
        .into_iter()
        .filter_map(|var| {
            let path = std::env::var_os(var).filter(|value| !value.is_empty())?;
            let pem = std::fs::read(&path).ok()?;
            Some((var, path, pem))
        })
        .collect()
}

/// The certificates of the bundles in [`EXTRA_CA_ENV`], which HTTPS
/// clients trust in addition to the OS trust store.
pub(crate) fn extra_certificates() -> Vec<reqwest::Certificate> {
    let mut extra = Vec::new();
    for (var, path, pem) in extra_ca_bundles() {
        match reqwest::Certificate::from_pem_bundle(&pem) {
            Ok(certs) => extra.extend(certs),
            Err(error) => {
                crate::ui::warn(&format!(
                    "{var}={} is not a PEM certificate bundle ({error}). Set {var} to a PEM file or unset it; the OS trust store is still used",
                    path.to_string_lossy()
                ));
            }
        }
    }
    extra
}

/// The client for small requests. HTTP/2 puts parallel requests to one host on
/// one connection.
pub fn client() -> Result<reqwest::Client> {
    build(reqwest::Client::builder())
}

/// The client for bottles and casks. HTTP/1.1 gives each parallel download its
/// own connection, as in brew, so one slow connection does not hold back the
/// others.
pub fn download_client() -> Result<reqwest::Client> {
    build(reqwest::Client::builder().http1_only())
}

fn build(builder: reqwest::ClientBuilder) -> Result<reqwest::Client> {
    let mut builder = builder
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(Duration::from_secs(60))
        .pool_max_idle_per_host(16)
        .tcp_nodelay(true);

    let extra = extra_certificates();
    if !extra.is_empty() {
        builder = builder.tls_certs_merge(extra);
    }
    builder
        .build()
        .context("create the HTTPS client (rustls with the OS certificate verifier)")
}

/// The CA file for git, which verifies TLS itself: Apple's git reads only
/// `/etc/ssl/cert.pem`, so it misses certificates that an MDM profile or a
/// corporate proxy adds to the keychain. The file holds the certificates the
/// OS trusts plus the bundles in [`EXTRA_CA_ENV`], and is rebuilt once a day.
/// `None` when git needs no help (Linux without extra bundles), when the user
/// chose a CA file (`GIT_SSL_CAINFO` or `http.sslCAInfo`), or when the OS
/// certificates cannot be read; git then uses its own default.
pub fn git_ca_file(paths: &crate::config::Paths) -> Option<std::path::PathBuf> {
    static FILE: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    FILE.get_or_init(|| {
        if std::env::var_os("GIT_SSL_CAINFO").is_some_and(|value| !value.is_empty()) {
            return None;
        }
        let configured = std::process::Command::new("git")
            .args(["config", "--get", "http.sslCAInfo"])
            .output()
            .is_ok_and(|output| !output.stdout.trim_ascii().is_empty());
        if configured {
            return None;
        }
        let extra = extra_ca_bundles();
        if !cfg!(target_os = "macos") && extra.is_empty() {
            return None;
        }
        let file = paths.cache.join("ferment/git-ca-bundle.pem");
        let fresh = std::fs::metadata(&file)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age < Duration::from_secs(24 * 60 * 60));
        if fresh && extra.is_empty() {
            return Some(file);
        }
        let mut pem = match crate::ca_bundle::os_trusted_pem() {
            Ok(pem) => pem,
            Err(error) => {
                crate::ui::warn(&format!(
                    "could not read the certificates the OS trusts ({error:#}); git uses its own CA file. Set GIT_SSL_CAINFO to a PEM bundle if git reports certificate errors"
                ));
                return None;
            }
        };
        for (_, _, extra) in extra {
            pem.extend_from_slice(&extra);
            if !pem.ends_with(b"\n") {
                pem.push(b'\n');
            }
        }
        let written = file.parent().is_some_and(|dir| {
            std::fs::create_dir_all(dir).is_ok()
                && tempfile::NamedTempFile::new_in(dir)
                    .and_then(|mut temp| {
                        std::io::Write::write_all(&mut temp, &pem)?;
                        temp.persist(&file).map_err(|error| error.error)
                    })
                    .is_ok()
        });
        written.then_some(file)
    })
    .clone()
}

/// A `git` command that verifies TLS with the certificates the OS trusts
/// (see [`git_ca_file`]) and never asks for credentials on the terminal.
pub fn git_command(paths: &crate::config::Paths) -> std::process::Command {
    let mut command = std::process::Command::new("git");
    command.env("GIT_TERMINAL_PROMPT", "0");
    if let Some(file) = git_ca_file(paths) {
        command.env("GIT_SSL_CAINFO", file);
    }
    command
}
