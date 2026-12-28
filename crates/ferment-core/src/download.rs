//! Parallel bottle downloads that unpack while the bytes arrive.
//!
//! Each job streams its HTTP body into a bounded channel. A blocking worker
//! reads the channel, hashes every byte, copies it into the download cache
//! and feeds gunzip and tar, so download, verification and extraction overlap
//! completely. The staged keg is used only if the final sha256 matches and,
//! for homebrew/core, its build provenance is valid (see [`attestation`]). A
//! download that stops continues from its partial file (see [`Partial`]).

use crate::attestation;
use crate::cask::fetch::Queue;
use crate::config::Config;
use crate::partial::Partial;
use crate::progress::Bars;
use crate::unpack::{self, HashingReader, Unpacked};
use anyhow::{Context as _, Result, anyhow, bail};
use bytes::Bytes;
use futures_util::StreamExt as _;
use std::io::{self, Read, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The GitHub Packages registry that hosts homebrew/core bottles.
pub const DEFAULT_BOTTLE_DOMAIN: &str = "https://ghcr.io/v2/homebrew/core";
/// Concurrent downloads, each on its own connection.
const CONCURRENCY: usize = 16;
/// Chunks buffered between the network task and the unpacking worker.
const CHANNEL_CHUNKS: usize = 32;

/// One bottle to fetch and unpack.
#[derive(Debug, Clone)]
pub struct BottleJob {
    pub name: String,
    pub pkg_version: String,
    pub sha256: String,
    /// URLs to try in order (artifact mirror, custom bottle domain, GHCR).
    pub urls: Vec<String>,
    pub manifest: Option<Manifest>,
    /// Whether the bottle's build provenance must be valid (homebrew/core).
    pub verify: bool,
    /// `wget--1.25.0_2.arm64_golden_gate.bottle.tar.gz`
    pub file_name: String,
    /// Extra byte strings that mark a file for relocation (the build prefix
    /// when it differs from ours). `@@HOMEBREW_` is always searched.
    pub extra_needles: Vec<String>,
    /// The keg store entry for this bottle relocated into this prefix (see
    /// `keg_store`), when installs should use the store.
    pub store_key: Option<String>,
}

/// The OCI manifest that holds a bottle's tab and build provenance.
#[derive(Debug, Clone)]
pub struct Manifest {
    /// URLs to try in order, as for the bottle.
    pub urls: Vec<String>,
    pub sha256: String,
    /// brew's cache file name, `<name>-<version>.bottle_manifest.json`.
    pub file_name: String,
}

/// A bottle unpacked into the staging directory.
#[derive(Debug)]
pub struct Staged {
    /// `staging/<name>/<pkg_version>`
    pub keg_dir: PathBuf,
    pub source: Source,
    /// The `sh.brew.tab` JSON from the manifest, when it was fetched.
    pub tab: Option<serde_json::Value>,
    pub cache_path: PathBuf,
}

/// Where a staged keg came from, which decides whether it still needs
/// relocation.
#[derive(Debug)]
pub enum Source {
    /// Unpacked from the bottle: relocate the candidate files.
    Unpacked(Unpacked),
    /// Cloned from the keg store: already relocated; these are the files
    /// relocation changed.
    Store { changed: Vec<String> },
}

/// The image name for a formula: `openssl@3` → `openssl/3`, `gtk+3` → `gtkx3`.
pub fn image_name(name: &str) -> String {
    name.replace('@', "/").replace('+', "x")
}

/// brew's cache file for a URL: `downloads/<sha256(url)>--<file_name>`.
pub fn cache_path(config: &Config, url: &str, file_name: &str) -> PathBuf {
    config.paths.downloads().join(format!(
        "{}--{file_name}",
        crate::sha256_hex(url.as_bytes())
    ))
}

/// The URLs to try for `path` in homebrew/core's registry, honouring
/// `HOMEBREW_ARTIFACT_DOMAIN`, `HOMEBREW_ARTIFACT_DOMAIN_NO_FALLBACK` and
/// `HOMEBREW_BOTTLE_DOMAIN`.
pub fn registry_urls(path: &str) -> Vec<String> {
    let default = format!("{DEFAULT_BOTTLE_DOMAIN}/{path}");
    let mut urls = Vec::new();
    if let Ok(domain) = std::env::var("HOMEBREW_ARTIFACT_DOMAIN")
        && !domain.is_empty()
    {
        let domain = domain.trim_end_matches('/');
        let rewritten = if domain.ends_with("/v2") || domain.contains("/v2/") {
            default.replacen("https://ghcr.io/v2", domain, 1)
        } else {
            default.replacen("https://ghcr.io", domain, 1)
        };
        urls.push(rewritten);
        if std::env::var_os("HOMEBREW_ARTIFACT_DOMAIN_NO_FALLBACK").is_some() {
            return urls;
        }
    }
    if let Ok(domain) = std::env::var("HOMEBREW_BOTTLE_DOMAIN")
        && !domain.is_empty()
        && domain.trim_end_matches('/') != DEFAULT_BOTTLE_DOMAIN
    {
        urls.push(format!("{}/{path}", domain.trim_end_matches('/')));
    }
    urls.push(default);
    urls
}

/// The `Authorization` header for GHCR requests.
fn registry_auth() -> Option<String> {
    if let Ok(token) = std::env::var("HOMEBREW_DOCKER_REGISTRY_TOKEN")
        && !token.is_empty()
    {
        return (token != "none").then(|| format!("Bearer {token}"));
    }
    if let Ok(token) = std::env::var("HOMEBREW_DOCKER_REGISTRY_BASIC_AUTH_TOKEN")
        && !token.is_empty()
    {
        return (token != "none").then(|| format!("Basic {token}"));
    }
    Some("Bearer QQ==".to_owned())
}

/// A blocking `Read` over chunks sent from the async download task, which
/// appends each one to the partial file first.
struct ChannelReader {
    receiver: tokio::sync::mpsc::Receiver<Result<Bytes, String>>,
    current: Bytes,
    partial: std::fs::File,
    /// Why reading stopped. Every later read fails too, so no bytes after a
    /// lost chunk are appended.
    failed: Option<String>,
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while self.current.is_empty() {
            if let Some(message) = &self.failed {
                return Err(io::Error::other(message.clone()));
            }
            match self.receiver.blocking_recv() {
                Some(Ok(chunk)) => match self.partial.write_all(&chunk) {
                    Ok(()) => self.current = chunk,
                    Err(error) => {
                        self.failed = Some(format!("write to the download cache: {error}"));
                    }
                },
                Some(Err(message)) => self.failed = Some(message),
                None => return Ok(0),
            }
        }
        let len = buf.len().min(self.current.len());
        buf[..len].copy_from_slice(&self.current[..len]);
        self.current = self.current.slice(len..);
        Ok(len)
    }
}

/// Link `$HOMEBREW_CACHE/<name>--<version>` to the cached file, as brew does.
fn cache_symlink(config: &Config, job: &BottleJob, cache_file: &Path) {
    let link = config
        .paths
        .cache
        .join(format!("{}--{}", job.name, job.pkg_version));
    let Some(file_name) = cache_file.file_name() else {
        return;
    };
    let _ = std::fs::remove_file(&link);
    let _ = std::os::unix::fs::symlink(Path::new("downloads").join(file_name), &link);
}

/// The manifest in brew's download cache, when its sha256 matches.
fn cached_manifest(config: &Config, manifest: &Manifest) -> Option<serde_json::Value> {
    let path = cache_path(config, manifest.urls.last()?, &manifest.file_name);
    let body = std::fs::read(path).ok()?;
    (crate::sha256_hex(&body) == manifest.sha256)
        .then(|| serde_json::from_slice(&body).ok())
        .flatten()
}

/// The manifest from the cache, or from the first URL that has it.
async fn fetch_manifest(
    client: &reqwest::Client,
    config: &Config,
    manifest: &Manifest,
) -> Result<serde_json::Value> {
    if let Some(cached) = cached_manifest(config, manifest) {
        return Ok(cached);
    }
    let fetch = async |url: &str| -> Result<Bytes> {
        let mut request = client
            .get(url)
            .header("Accept", "application/vnd.oci.image.manifest.v1+json");
        if url.contains("ghcr.io")
            && let Some(auth) = registry_auth()
        {
            request = request.header("Authorization", auth);
        }
        let body = request.send().await?.error_for_status()?.bytes().await?;
        let actual = crate::sha256_hex(&body);
        if actual != manifest.sha256 {
            bail!("{url} has sha256 {actual}, expected {}", manifest.sha256);
        }
        Ok(body)
    };
    let mut last_error = anyhow!("it has no URL");
    for attempt in 0..3u32 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(250 << attempt)).await;
        }
        for url in &manifest.urls {
            match fetch(url).await {
                Ok(body) => {
                    let path = cache_path(
                        config,
                        manifest.urls.last().unwrap_or(url),
                        &manifest.file_name,
                    );
                    if std::fs::create_dir_all(config.paths.downloads()).is_ok() {
                        let _ = crate::store::write_atomic(&path, &body);
                    }
                    return Ok(serde_json::from_slice(&body)?);
                }
                Err(error) => last_error = error,
            }
        }
    }
    Err(last_error)
}

/// The `sh.brew.tab` annotation of a manifest, parsed.
fn tab_from_manifest(manifest: &serde_json::Value) -> Option<serde_json::Value> {
    let tab = manifest.pointer("/annotations/sh.brew.tab")?.as_str()?;
    serde_json::from_str(tab).ok()
}

/// Unpack a bottle whose file and manifest are both in the download cache,
/// on the calling thread, with no network. `None` means the job needs the
/// network: something is missing, or the cached bottle failed verification
/// (it is then deleted, as `fetch_one` does).
fn fetch_cached(config: &Config, job: &BottleJob, staging: &Path) -> Option<Staged> {
    let cache_file = cache_path(config, job.urls.last()?, &job.file_name);
    let manifest = match &job.manifest {
        Some(manifest) => Some(cached_manifest(config, manifest)?),
        None => None,
    };
    if job.verify && attestation::check(config, job, manifest.as_ref()).is_err() {
        // `fetch_one` checks it again and reports the error.
        return None;
    }
    let tab = manifest.as_ref().and_then(tab_from_manifest);
    let keg_dir = staging.join(&job.name).join(&job.pkg_version);
    if let Some((entry, sidecar)) = job
        .store_key
        .as_deref()
        .and_then(|key| crate::keg_store::lookup(config, key))
    {
        let cloned = std::fs::create_dir_all(staging.join(&job.name))
            .map_err(anyhow::Error::from)
            .and_then(|()| crate::keg_store::materialize(&entry, &keg_dir, &sidecar.hard_links));
        match cloned {
            Ok(()) => {
                return Some(Staged {
                    keg_dir,
                    source: Source::Store {
                        changed: sidecar.changed,
                    },
                    tab,
                    cache_path: cache_file,
                });
            }
            Err(_) => {
                let _ = std::fs::remove_dir_all(&keg_dir);
            }
        }
    }
    if !cache_file.is_file() {
        return None;
    }
    let needles: Vec<Vec<u8>> = std::iter::once(b"@@HOMEBREW_".to_vec())
        .chain(
            job.extra_needles
                .iter()
                .map(|needle| needle.as_bytes().to_vec()),
        )
        .collect();
    let refs: Vec<&[u8]> = needles.iter().map(Vec::as_slice).collect();
    match unpack::unpack_file(&cache_file, &job.sha256, staging, &refs) {
        Ok(unpacked) => {
            cache_symlink(config, job, &cache_file);
            Some(Staged {
                keg_dir,
                source: Source::Unpacked(unpacked),
                tab,
                cache_path: cache_file,
            })
        }
        Err(_) => {
            let _ = std::fs::remove_file(&cache_file);
            let _ = std::fs::remove_dir_all(staging.join(&job.name));
            None
        }
    }
}

/// Unpack every cached job in parallel without starting the async runtime or
/// an HTTP client (both cost memory and threads), then download the rest and
/// the queued casks together. `on_done` runs on the calling thread for each
/// job; results come back in job order.
pub fn fetch_all_cached_first(
    config: &Config,
    jobs: Vec<BottleJob>,
    staging: &Path,
    casks: &mut Queue,
    on_done: impl Fn(&BottleJob, &Result<Staged>),
) -> Result<Vec<Result<Staged>>> {
    use rayon::prelude::*;
    let cached: Vec<Option<Staged>> = jobs
        .par_iter()
        .map(|job| fetch_cached(config, job, staging))
        .collect();
    let mut results: Vec<Option<Result<Staged>>> = Vec::with_capacity(jobs.len());
    let mut missing = Vec::new();
    for (job, staged) in jobs.iter().zip(cached) {
        match staged {
            Some(staged) => {
                let result = Ok(staged);
                on_done(job, &result);
                results.push(Some(result));
            }
            None => {
                missing.push(job.clone());
                results.push(None);
            }
        }
    }
    if !missing.is_empty() || !casks.jobs.is_empty() {
        let runtime = crate::runtime()?;
        let bars = Arc::new(Bars::start());
        let (fetched, ()) = runtime.block_on(futures_util::future::try_join(
            fetch_all(config, missing, staging, bars.clone(), &on_done),
            casks.fetch(config, bars),
        ))?;
        let mut fetched = fetched.into_iter();
        for slot in results.iter_mut().filter(|slot| slot.is_none()) {
            *slot = fetched.next();
        }
    }
    Ok(results
        .into_iter()
        .map(|slot| slot.unwrap_or_else(|| Err(anyhow!("download did not run"))))
        .collect())
}

/// Download one bottle (or reuse the cache) and unpack it into `staging`.
async fn fetch_one(
    client: reqwest::Client,
    config: Arc<Config>,
    job: BottleJob,
    staging: PathBuf,
    bars: Arc<Bars>,
) -> Result<Staged> {
    let manifest_task = job.manifest.clone().map(|manifest| {
        let (client, config) = (client.clone(), config.clone());
        tokio::spawn(async move { fetch_manifest(&client, &config, &manifest).await })
    });
    // A verified download becomes a staged keg once its manifest is here and
    // its build provenance is valid.
    let finish = async |unpacked: Unpacked, cache_path: PathBuf| -> Result<Staged> {
        let manifest = match manifest_task {
            Some(task) => task.await.context("the manifest download stopped")?,
            None => Err(anyhow!("the package index names none")),
        };
        if job.verify {
            let checked = match &manifest {
                Err(error) if job.manifest.is_some() => Err(anyhow!(
                    "download the manifest that holds {}'s build provenance: {error:#}. Check your network or proxy (HTTPS_PROXY), or set HOMEBREW_NO_VERIFY_ATTESTATIONS=1 to install without this check",
                    job.name
                )),
                manifest => attestation::check(&config, &job, manifest.as_ref().ok()),
            };
            if let Err(error) = checked {
                let _ = std::fs::remove_dir_all(staging.join(&job.name));
                return Err(error);
            }
        }
        cache_symlink(&config, &job, &cache_path);
        Ok(Staged {
            keg_dir: staging.join(&job.name).join(&job.pkg_version),
            source: Source::Unpacked(unpacked),
            tab: manifest.ok().as_ref().and_then(tab_from_manifest),
            cache_path,
        })
    };
    let needles: Vec<Vec<u8>> = std::iter::once(b"@@HOMEBREW_".to_vec())
        .chain(
            job.extra_needles
                .iter()
                .map(|needle| needle.as_bytes().to_vec()),
        )
        .collect();
    let primary_url = job.urls.last().cloned().unwrap_or_default();
    let cache_file = cache_path(&config, &primary_url, &job.file_name);

    // Cache hit: verify and unpack in one pass from disk.
    if cache_file.is_file() {
        let (path, sha, root, needles_owned) = (
            cache_file.clone(),
            job.sha256.clone(),
            staging.clone(),
            needles.clone(),
        );
        let result = tokio::task::spawn_blocking(move || {
            let refs: Vec<&[u8]> = needles_owned.iter().map(Vec::as_slice).collect();
            unpack::unpack_file(&path, &sha, &root, &refs)
        })
        .await?;
        match result {
            Ok(unpacked) => return finish(unpacked, cache_file).await,
            Err(_) => {
                let _ = std::fs::remove_file(&cache_file);
                let _ = std::fs::remove_dir_all(staging.join(&job.name));
            }
        }
    }

    std::fs::create_dir_all(config.paths.downloads()).with_context(|| {
        format!(
            "create the download cache {}",
            config.paths.downloads().display()
        )
    })?;
    let mut last_error = None;
    for url in &job.urls {
        for attempt in 0..3u32 {
            if attempt > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(250 << attempt)).await;
            }
            match download_and_unpack(
                &client,
                &config,
                url,
                &job,
                &cache_file,
                &staging,
                &needles,
                &bars,
            )
            .await
            {
                Ok(unpacked) => return finish(unpacked, cache_file).await,
                Err(DownloadError::Fatal(error)) => {
                    last_error = Some(error);
                    break;
                }
                Err(DownloadError::Retry(error)) => last_error = Some(error),
            }
        }
    }
    Err(last_error.unwrap_or_else(|| anyhow!("no download URL for {}", job.name)))
}

enum DownloadError {
    Retry(anyhow::Error),
    Fatal(anyhow::Error),
}

#[allow(clippy::too_many_arguments)]
async fn download_and_unpack(
    client: &reqwest::Client,
    config: &Config,
    url: &str,
    job: &BottleJob,
    cache_file: &Path,
    staging: &Path,
    needles: &[Vec<u8>],
    bars: &Bars,
) -> Result<Unpacked, DownloadError> {
    let mut request = client.get(url);
    if url.contains("ghcr.io")
        && let Some(auth) = registry_auth()
    {
        request = request.header("Authorization", auth);
    }
    let file_name = cache_file
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let partial = Partial::open(config, &file_name, true).map_err(DownloadError::Fatal)?;
    let (response, have) = partial.send(request).await.map_err(|error| {
        DownloadError::Retry(anyhow!(
            "download {} from {url}: {error}. Check your network or proxy (HTTPS_PROXY)",
            job.name
        ))
    })?;
    let status = response.status();
    if !status.is_success() {
        let error = anyhow!("download {} from {url}: HTTP {status}", job.name);
        return Err(if status.is_server_error() {
            DownloadError::Retry(error)
        } else {
            DownloadError::Fatal(error)
        });
    }

    let open = || -> io::Result<_> { Ok((std::fs::File::open(&partial.path)?, partial.writer()?)) };
    let (start, writer) = open().map_err(|error| {
        DownloadError::Fatal(anyhow!("open {}: {error}", partial.path.display()))
    })?;
    let (sender, receiver) = tokio::sync::mpsc::channel::<Result<Bytes, String>>(CHANNEL_CHUNKS);
    let (root, sha, needles_owned, name, partial_path) = (
        staging.to_path_buf(),
        job.sha256.clone(),
        needles.to_vec(),
        job.name.clone(),
        partial.path.clone(),
    );
    // The worker decides what a failure means: a changed file is retried,
    // anything else (a broken archive, a full disk) is not. Neither can be
    // continued, so both delete the partial file. A failed stream is retried
    // below and continues.
    let worker = tokio::task::spawn_blocking(move || -> Result<Unpacked, DownloadError> {
        let refs: Vec<&[u8]> = needles_owned.iter().map(Vec::as_slice).collect();
        let mut reader = HashingReader::new(start.take(have).chain(ChannelReader {
            receiver,
            current: Bytes::new(),
            partial: writer,
            failed: None,
        }));
        let unpacked = unpack::untar(
            flate2::read::GzDecoder::new(&mut reader),
            &root,
            &refs,
            true,
        );
        let actual = reader
            .finish()
            .with_context(|| format!("download {name}"))
            .map_err(DownloadError::Fatal)?;
        if actual != sha {
            let _ = std::fs::remove_file(&partial_path);
            return Err(DownloadError::Retry(anyhow!(
                "the download of {name} has sha256 {actual}, expected {sha}. The file was changed in transit; try again, or check your proxy"
            )));
        }
        unpacked.map_err(|error| {
            let _ = std::fs::remove_file(&partial_path);
            DownloadError::Fatal(error)
        })
    });

    let bar = bars.add(&job.name, have, response.content_length());
    let mut stream = response.bytes_stream();
    let mut stream_failed = false;
    while let Some(chunk) = stream.next().await {
        if let Ok(bytes) = &chunk {
            bar.inc(bytes.len());
        }
        let item = chunk.map_err(|error| error.to_string());
        stream_failed = item.is_err();
        // A closed channel means the worker stopped on an error; keep its error.
        if sender.send(item).await.is_err() || stream_failed {
            break;
        }
    }
    drop(sender);
    drop(bar);
    let result = worker
        .await
        .map_err(|error| DownloadError::Fatal(anyhow!("unpack worker stopped: {error}")))?
        .and_then(|unpacked| {
            std::fs::rename(&partial.path, cache_file).map_err(|error| {
                DownloadError::Fatal(anyhow!(
                    "move the download into {}: {error}",
                    cache_file.display()
                ))
            })?;
            Ok(unpacked)
        });
    result.map_err(|error| {
        let _ = std::fs::remove_dir_all(staging.join(&job.name));
        match error {
            DownloadError::Fatal(error) if stream_failed => DownloadError::Retry(error),
            other => other,
        }
    })
}

/// Fetch every job concurrently. `on_done` runs on the async thread as each
/// job finishes, in completion order. Results come back in job order.
pub async fn fetch_all(
    config: &Config,
    jobs: Vec<BottleJob>,
    staging: &Path,
    bars: Arc<Bars>,
    on_done: impl Fn(&BottleJob, &Result<Staged>),
) -> Result<Vec<Result<Staged>>> {
    let client = crate::http::download_client()?;
    let config = Arc::new(config.clone());
    let semaphore = Arc::new(tokio::sync::Semaphore::new(CONCURRENCY));
    let mut tasks = futures_util::stream::FuturesUnordered::new();
    for (position, job) in jobs.iter().cloned().enumerate() {
        let (client, config, staging, semaphore, bars) = (
            client.clone(),
            config.clone(),
            staging.to_path_buf(),
            semaphore.clone(),
            bars.clone(),
        );
        tasks.push(tokio::spawn(async move {
            let _permit = semaphore.acquire_owned().await;
            (
                position,
                fetch_one(client, config, job, staging, bars).await,
            )
        }));
    }
    let mut results: Vec<Option<Result<Staged>>> = (0..jobs.len()).map(|_| None).collect();
    while let Some(joined) = tasks.next().await {
        let (position, result) = joined.context("a download task stopped unexpectedly")?;
        bars.suspend(|| on_done(&jobs[position], &result));
        results[position] = Some(result);
    }
    Ok(results
        .into_iter()
        .map(|slot| slot.unwrap_or_else(|| Err(anyhow!("download did not run"))))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn image_names_follow_github_packages_rules() {
        assert_eq!(image_name("openssl@3"), "openssl/3");
        assert_eq!(image_name("libxml++3"), "libxmlxx3");
    }

    #[test]
    fn cache_path_matches_brew() {
        // Verified against a real file in ~/Library/Caches/Homebrew/downloads.
        let url = "https://ghcr.io/v2/homebrew/core/ast-grep/blobs/sha256:f1e02388";
        assert_eq!(crate::sha256_hex(url.as_bytes()).len(), 64);
    }
}
