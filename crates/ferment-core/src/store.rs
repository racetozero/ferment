//! Fetch the signed Homebrew API file and keep the binary index current.

use crate::config::Config;
use crate::index::{self, Index};
use crate::ui;
use anyhow::{Context as _, Result, bail};
use std::io::Read as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::time::{Duration, SystemTime};

pub fn api_domain() -> String {
    std::env::var("HOMEBREW_API_DOMAIN")
        .ok()
        .filter(|domain| !domain.is_empty())
        .unwrap_or_else(|| "https://formulae.brew.sh/api".to_owned())
        .trim_end_matches('/')
        .to_owned()
}

fn fingerprint(path: &Path) -> Option<(u64, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime_ns = meta.mtime() as u64 * 1_000_000_000 + meta.mtime_nsec() as u64;
    Some((meta.len(), mtime_ns))
}

/// Write `bytes` to `path` through a temporary file and a rename, so readers
/// never see a partial file.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    write_parts_atomic(path, &[bytes])
}

/// [`write_atomic`] of `parts`, one after the other.
pub(crate) fn write_parts_atomic(path: &Path, parts: &[&[u8]]) -> Result<()> {
    let parent = path
        .parent()
        .context("a cache path has no parent directory")?;
    std::fs::create_dir_all(parent)
        .with_context(|| format!("create the cache directory {}", parent.display()))?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)
        .with_context(|| format!("create a temporary file in {}", parent.display()))?;
    for part in parts {
        std::io::Write::write_all(&mut temp, part)
            .with_context(|| format!("write {}", path.display()))?;
    }
    // Temporary files are private (0600); cached files are ordinary 0644
    // files, so a file a formula installs from the cache gets brew's mode.
    use std::os::unix::fs::PermissionsExt as _;
    temp.as_file()
        .set_permissions(std::fs::Permissions::from_mode(0o644))
        .with_context(|| format!("set the mode of {}", path.display()))?;
    temp.persist(path)
        .with_context(|| format!("move the new file into place at {}", path.display()))?;
    Ok(())
}

/// Rebuild the index from the signed file already on disk.
fn rebuild_from_jws(config: &Config, tag: &str) -> Result<()> {
    let api = config.paths.api_cache();
    let jws = index::jws_path(&api, tag);
    let bytes = std::fs::read(&jws).with_context(|| format!("read {}", jws.display()))?;
    let payload = index::verify_jws(&bytes)?;
    drop(bytes);
    write_index(config, tag, &payload)
}

/// Index the payload of the signed file on disk.
fn write_index(config: &Config, tag: &str, payload: &str) -> Result<()> {
    let api = config.paths.api_cache();
    let source = fingerprint(&index::jws_path(&api, tag)).unwrap_or_default();
    index::write(
        &index::index_path(&api, tag),
        payload,
        &config.platform,
        source,
    )
}

/// Whether the API file is older than `HOMEBREW_AUTO_UPDATE_SECS` (default one day).
pub fn needs_auto_update(config: &Config) -> bool {
    if std::env::var_os("HOMEBREW_NO_AUTO_UPDATE").is_some()
        || std::env::var_os("FERMENT_NO_AUTO_UPDATE").is_some()
    {
        return false;
    }
    let seconds = std::env::var("HOMEBREW_AUTO_UPDATE_SECS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(86_400u64);
    let jws = index::jws_path(&config.paths.api_cache(), &config.platform.bottle_tag());
    let Ok(modified) = std::fs::metadata(&jws).and_then(|meta| meta.modified()) else {
        return true;
    };
    SystemTime::now()
        .duration_since(modified)
        .is_ok_and(|age| age > Duration::from_secs(seconds))
}

/// Read a matching local index without downloading or rebuilding anything.
pub fn cached_index(config: &Config) -> Option<Index> {
    let tag = config.platform.bottle_tag();
    let api = config.paths.api_cache();
    let path = index::index_path(&api, &tag);
    let current = fingerprint(&index::jws_path(&api, &tag))?;
    if Index::source_fingerprint(&path)? != current {
        return None;
    }
    Index::open(&path).ok()
}

/// Open the index, rebuilding it from the signed file when `brew update`
/// replaced that file, or downloading it when nothing is cached yet.
pub fn open_index(config: &Config) -> Result<Index> {
    let tag = config.platform.bottle_tag();
    let api = config.paths.api_cache();
    let index_path = index::index_path(&api, &tag);
    let jws = index::jws_path(&api, &tag);
    let current = fingerprint(&jws);
    match (Index::source_fingerprint(&index_path), current) {
        (Some(built_from), Some(now)) if built_from == now => {}
        (_, Some(_)) => rebuild_from_jws(config, &tag)?,
        (_, None) => {
            let runtime = crate::runtime()?;
            runtime.block_on(update(config, false))?;
        }
    }
    Index::open(&index_path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateOutcome {
    /// The server returned 304 Not Modified.
    Unchanged,
    /// A new file was downloaded and indexed.
    Updated,
}

/// Download `internal/packages.<tag>.jws.json` if it changed, verify it, and
/// rebuild the index. Matches `brew update`'s cache files so both tools share
/// one download.
pub async fn update(config: &Config, force: bool) -> Result<UpdateOutcome> {
    let tag = config.platform.bottle_tag();
    let api = config.paths.api_cache();
    let jws = index::jws_path(&api, &tag);
    let etag_path = jws.with_extension("json.etag");
    let url = format!("{}/internal/packages.{tag}.jws.json", api_domain());

    let client = crate::http::client()?;
    let mut request = client.get(&url).header("Accept-Encoding", "gzip");
    let have_file = jws.exists();
    if have_file
        && !force
        && let Ok(etag) = std::fs::read_to_string(&etag_path)
        && !etag.trim().is_empty()
    {
        request = request.header("If-None-Match", etag.trim());
    }
    let response = request
        .send()
        .await
        .with_context(|| format!("download the Homebrew package list from {url}. Check your network or proxy settings (HTTPS_PROXY), or set HOMEBREW_API_DOMAIN to a mirror"))?;
    let status = response.status();
    if status == reqwest::StatusCode::NOT_MODIFIED {
        // Touch the file so the auto-update interval restarts, as brew does.
        let _ = std::fs::File::options()
            .write(true)
            .open(&jws)
            .and_then(|file| file.set_modified(SystemTime::now()));
        let index_path = index::index_path(&api, &tag);
        let source = fingerprint(&jws).unwrap_or_default();
        if Index::source_fingerprint(&index_path).is_some() {
            Index::rewrite_source_fingerprint(&index_path, source)?;
        } else {
            rebuild_from_jws(config, &tag)?;
        }
        return Ok(UpdateOutcome::Unchanged);
    }
    if !status.is_success() {
        bail!(
            "{url} returned HTTP {status}. The bottle tag `{tag}` may be unsupported; set FERMENT_BOTTLE_TAG to a supported tag such as arm64_sequoia, or try again later"
        );
    }
    let gzipped = response
        .headers()
        .get(reqwest::header::CONTENT_ENCODING)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"gzip"));
    let etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = response
        .bytes()
        .await
        .with_context(|| format!("read the response from {url}"))?;
    let envelope = if gzipped {
        // The last four bytes hold the decoded size; deflate reaches 1032:1.
        let size = body
            .last_chunk()
            .map_or(0, |size| u32::from_le_bytes(*size) as usize);
        let mut decoded = Vec::with_capacity(size.min(body.len().saturating_mul(1032)));
        flate2::read::MultiGzDecoder::new(&body[..])
            .read_to_end(&mut decoded)
            .with_context(|| format!("decompress the gzip response from {url}"))?;
        decoded
    } else {
        body.to_vec()
    };
    drop(body);
    let config = config.clone();
    tokio::task::spawn_blocking(move || -> Result<()> {
        let payload = index::verify_jws(&envelope)?;
        write_atomic(&jws, &envelope)?;
        if let Some(etag) = etag {
            write_atomic(&etag_path, etag.as_bytes())?;
            write_atomic(&jws.with_extension("json.etag.url"), url.as_bytes())?;
        }
        drop(envelope);
        write_index(&config, &tag, &payload)
    })
    .await
    .context("the index build task stopped unexpectedly")??;
    Ok(UpdateOutcome::Updated)
}

/// Run `update` before a command that installs, when the cache is stale.
pub fn auto_update(config: &Config) {
    if !needs_auto_update(config) {
        return;
    }
    let tap_paths = config.paths.clone();
    let taps = std::thread::spawn(move || crate::tap::update_all(&tap_paths));
    let result = crate::runtime().and_then(|runtime| runtime.block_on(update(config, false)));
    let _ = taps.join();
    if let Err(error) = result {
        ui::warn(&format!("could not update the package list: {error:#}"));
    }
}
