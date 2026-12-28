//! Cask downloads into brew's cache, in parallel.
//!
//! The cache file is `downloads/<sha256(url)>--<basename>` where the basename
//! comes from the last `Content-Disposition` or the final URL, so an
//! existing download from either tool is reused without any network request
//! when its sha256 matches. `Cask/<token>--<version><ext>` links to it.
//! The download gets the `com.apple.quarantine` attribute before the
//! checksum is verified, as brew does.

use crate::config::Config;
use crate::partial::Partial;
use crate::progress::Bars;
use crate::ui;
use anyhow::{Context as _, Result, anyhow, bail};
use futures_util::StreamExt as _;
use serde_json::{Map, Value};
use sha2::Digest as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncWriteExt as _;

/// Concurrent cask downloads.
const CONCURRENCY: usize = 8;
/// brew's `:fake`/`:browser` user agent (`global.rb`).
const BROWSER_USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/27.0 Safari/605.1.15";
pub const QUARANTINE: &str = "com.apple.quarantine";

/// One cask download.
#[derive(Debug, Clone)]
pub struct FetchJob {
    pub token: String,
    pub version: String,
    pub url: String,
    /// `None` for `sha256 :no_check`.
    pub sha256: Option<String>,
    /// Decoded `url_kwargs` (`user_agent`, `referer`, `cookies`, `header`,
    /// `using`, `data`).
    pub url_kwargs: Map<String, Value>,
    pub quarantine: bool,
}

/// A verified download in the cache.
#[derive(Debug, Clone)]
pub struct Fetched {
    pub path: PathBuf,
    pub sha256: String,
    pub from_cache: bool,
}

/// Cask downloads that wait for the next batch, so they run together with
/// the bottles of the same command, as in brew.
#[derive(Default)]
pub struct Queue {
    pub jobs: Vec<FetchJob>,
    /// One result for each job, in order, once `jobs` is empty again.
    pub results: Vec<Result<Fetched>>,
    pub quiet: bool,
}

impl Queue {
    /// Download the waiting jobs and report each one as it finishes.
    pub async fn fetch(&mut self, config: &Config, bars: Arc<Bars>) -> Result<()> {
        if self.jobs.is_empty() {
            return Ok(());
        }
        let jobs = std::mem::take(&mut self.jobs);
        let quiet = self.quiet;
        self.results = fetch_all(config, jobs, bars, |job, result| {
            if quiet {
                return;
            }
            let mark = match (ui::emoji(), result) {
                (false, _) => "==>",
                (true, Ok(_)) => "✔︎",
                (true, Err(_)) => "✘",
            };
            ui::say_download(format_args!("{mark} Cask {} ({})", job.token, job.version));
        })
        .await?;
        Ok(())
    }
}

pub fn sha256_file(path: &Path) -> Result<String> {
    Ok(crate::hex(&hash_file(path)?.finalize()))
}

fn hash_file(path: &Path) -> Result<sha2::Sha256> {
    use std::io::Read as _;
    let mut file = std::fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut hasher = sha2::Sha256::new();
    let mut buffer = vec![0u8; 1 << 20];
    loop {
        let read = file
            .read(&mut buffer)
            .with_context(|| format!("read {}", path.display()))?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
    }
    Ok(hasher)
}

/// Whether a URL is a git checkout (Google Fonts casks), which ferment
/// does not download.
pub fn is_git(url: &str, kwargs: &Map<String, Value>) -> bool {
    kwargs.get("using").and_then(Value::as_str) == Some("git")
        || kwargs.contains_key("branch")
        || kwargs.contains_key("only_path")
        || url.ends_with(".git")
        || url.starts_with("git://")
}

/// `<sha256(url)>--`, the cache file prefix for a URL.
pub fn cache_prefix(config: &Config, url: &str) -> String {
    crate::download::cache_path(config, url, "")
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// A cached download for `url` (any basename), like brew's lookup.
pub fn find_cached(config: &Config, url: &str) -> Option<PathBuf> {
    let prefix = cache_prefix(config, url);
    let entries = std::fs::read_dir(config.paths.downloads()).ok()?;
    entries
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .find(|name| {
            name.starts_with(&prefix) && !name.ends_with(".incomplete") && name.len() > prefix.len()
        })
        .map(|name| config.paths.downloads().join(name))
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(byte) = u8::from_str_radix(
                std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("zz"),
                16,
            )
        {
            out.push(byte);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The file name from a `Content-Disposition` header (`filename*` first).
pub fn disposition_filename(header: &str) -> Option<String> {
    let mut plain = None;
    for part in header.split(';').map(str::trim) {
        if let Some(value) = part.strip_prefix("filename*=") {
            let value = value.trim_matches('"');
            let encoded = value.splitn(3, '\'').nth(2).unwrap_or(value);
            return Some(percent_decode(encoded));
        }
        if let Some(value) = part.strip_prefix("filename=") {
            plain = Some(value.trim_matches('"').to_owned());
        }
    }
    plain
}

/// brew's `parse_basename`: the last path component, or a query value with
/// an extension when the URL did not redirect.
pub fn url_basename(url: &str, redirected: bool) -> String {
    let (path, query) = url
        .split_once('?')
        .map_or((url, ""), |(path, query)| (path, query));
    let path = path.split_once('#').map_or(path, |(path, _)| path);
    let last = percent_decode(path.trim_end_matches('/').rsplit('/').next().unwrap_or(""));
    if last.contains('.') {
        return last;
    }
    if !redirected
        && let Some(value) = query
            .split('&')
            .filter_map(|pair| pair.split_once('=').map(|(_, value)| percent_decode(value)))
            .rfind(|value| Path::new(value).extension().is_some())
    {
        return value.rsplit('/').next().unwrap_or(&value).to_owned();
    }
    if last.is_empty() {
        "download".to_owned()
    } else {
        last
    }
}

/// A file name safe to use in the cache directory.
fn sanitize(name: &str) -> String {
    let name = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let name: String = name
        .chars()
        .map(|ch| if ch.is_control() { '_' } else { ch })
        .collect();
    if name.is_empty() || name == "." || name == ".." {
        "download".to_owned()
    } else {
        name
    }
}

/// A quarantine attribute value: `flags;hex time;agent;UUID`.
pub fn quarantine_value(flags: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let seed = format!(
        "{}{}{:?}",
        now.as_nanos(),
        std::process::id(),
        std::thread::current().id()
    );
    let digest = crate::hex(&sha2::Sha256::digest(seed.as_bytes())).to_uppercase();
    let uuid = format!(
        "{}-{}-{}-{}-{}",
        &digest[0..8],
        &digest[8..12],
        &digest[12..16],
        &digest[16..20],
        &digest[20..32]
    );
    format!("{flags};{:x};Homebrew Cask;{uuid}", now.as_secs())
}

/// Quarantine a download unless it already carries the attribute.
pub fn quarantine(path: &Path) -> Result<()> {
    if matches!(xattr::get(path, QUARANTINE), Ok(Some(_))) {
        return Ok(());
    }
    xattr::set(path, QUARANTINE, quarantine_value("0081").as_bytes())
        .with_context(|| format!("set the quarantine attribute on {}", path.display()))
}

/// `Cask/<token>--<version><ext>` → `../downloads/<file>`.
fn cask_symlink(config: &Config, job: &FetchJob, file: &Path) {
    let Some(name) = file.file_name() else { return };
    let ext = file
        .extension()
        .map(|ext| format!(".{}", ext.to_string_lossy()))
        .unwrap_or_default();
    let dir = config.paths.cache.join("Cask");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let link = dir.join(format!("{}--{}{ext}", job.token, job.version));
    let _ = std::fs::remove_file(&link);
    let _ = std::os::unix::fs::symlink(Path::new("../downloads").join(name), &link);
}

fn build_request(client: &reqwest::Client, job: &FetchJob) -> reqwest::RequestBuilder {
    let kwargs = &job.url_kwargs;
    let mut request = if kwargs.get("using").and_then(Value::as_str) == Some("post") {
        let request = client.post(&job.url);
        match kwargs.get("data").and_then(Value::as_object) {
            Some(data) => {
                let encode = |text: &str| -> String {
                    text.bytes()
                        .map(|byte| match byte {
                            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                                (byte as char).to_string()
                            }
                            other => format!("%{other:02X}"),
                        })
                        .collect()
                };
                let body: Vec<String> = data
                    .iter()
                    .map(|(key, value)| {
                        format!(
                            "{}={}",
                            encode(key),
                            encode(
                                &value
                                    .as_str()
                                    .map_or_else(|| value.to_string(), str::to_owned)
                            )
                        )
                    })
                    .collect();
                request
                    .header("Content-Type", "application/x-www-form-urlencoded")
                    .body(body.join("&"))
            }
            None => request,
        }
    } else {
        client.get(&job.url)
    };
    request = request.header("Accept-Language", "en");
    match kwargs.get("user_agent").and_then(Value::as_str) {
        Some("fake" | "browser") => request = request.header("User-Agent", BROWSER_USER_AGENT),
        Some("default" | "curl") | None => {}
        Some(custom) => request = request.header("User-Agent", custom),
    }
    if let Some(referer) = kwargs.get("referer").and_then(Value::as_str) {
        request = request.header("Referer", referer);
    }
    if let Some(cookies) = kwargs.get("cookies").and_then(Value::as_object) {
        let text: Vec<String> = cookies
            .iter()
            .map(|(key, value)| format!("{key}={}", value.as_str().unwrap_or_default()))
            .collect();
        request = request.header("Cookie", text.join(";"));
    }
    let headers: Vec<&str> = match kwargs.get("header") {
        Some(Value::String(one)) => vec![one.as_str()],
        Some(Value::Array(list)) => list.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    for header in headers {
        if let Some((name, value)) = header.split_once(':') {
            request = request.header(name.trim(), value.trim());
        }
    }
    request
}

enum Failure {
    Retry(anyhow::Error),
    Fatal(anyhow::Error),
}

/// Download into `<sha256(url)>.incomplete`, hashing as bytes arrive, then
/// rename. Returns the final path, its sha256 and whether the download
/// continued an earlier one.
async fn download(
    client: &reqwest::Client,
    config: &Config,
    job: &FetchJob,
    bars: &Bars,
) -> Result<(PathBuf, String, bool), Failure> {
    // Without a checksum, nothing would show that the file at the URL changed
    // between the two parts. A POST request has no parts.
    let resumable =
        job.sha256.is_some() && job.url_kwargs.get("using").and_then(Value::as_str) != Some("post");
    let partial = Partial::open(config, &crate::sha256_hex(job.url.as_bytes()), resumable)
        .map_err(Failure::Fatal)?;
    let (response, have) = partial
        .send(build_request(client, job))
        .await
        .map_err(|error| {
            Failure::Retry(anyhow!(
                "download {} from {}: {error}. Check your network or proxy (HTTPS_PROXY)",
                job.token,
                job.url
            ))
        })?;
    let status = response.status();
    if !status.is_success() {
        let error = anyhow!(
            "download {} from {}: the server answered HTTP {status}. Try again later, or run `fm update` if the URL is outdated",
            job.token,
            job.url
        );
        return Err(if status.is_server_error() {
            Failure::Retry(error)
        } else {
            Failure::Fatal(error)
        });
    }
    let final_url = response.url().to_string();
    let name = response
        .headers()
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|value| value.to_str().ok())
        .and_then(disposition_filename)
        .unwrap_or_else(|| url_basename(&final_url, final_url != job.url));
    let target = config.paths.downloads().join(format!(
        "{}{}",
        cache_prefix(config, &job.url),
        sanitize(&name)
    ));
    let fatal = |error: std::io::Error, what: &str| {
        Failure::Fatal(anyhow!("{what} {}: {error}", partial.path.display()))
    };
    let mut hasher = if have > 0 {
        let path = partial.path.clone();
        tokio::task::spawn_blocking(move || hash_file(&path))
            .await
            .context("hash a partial download")
            .flatten()
            .map_err(Failure::Fatal)?
    } else {
        sha2::Sha256::new()
    };
    let mut file =
        tokio::fs::File::from_std(partial.writer().map_err(|error| fatal(error, "open"))?);
    let bar = bars.add(&job.token, have, response.content_length());
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(error) => {
                // The next attempt continues after the bytes written so far.
                let _ = file.flush().await;
                return Err(Failure::Retry(anyhow!(
                    "download {} from {}: {error}",
                    job.token,
                    job.url
                )));
            }
        };
        hasher.update(&chunk);
        bar.inc(chunk.len());
        file.write_all(&chunk)
            .await
            .map_err(|error| fatal(error, "write"))?;
    }
    drop(bar);
    file.flush().await.map_err(|error| fatal(error, "write"))?;
    drop(file);
    tokio::fs::rename(&partial.path, &target)
        .await
        .map_err(|error| fatal(error, "rename"))?;
    Ok((target, crate::hex(&hasher.finalize()), have > 0))
}

fn mismatch(job: &FetchJob, expected: &str, actual: &str) -> anyhow::Error {
    anyhow!(
        "Cask {} ({}) reports different checksum: {expected}\n       SHA-256 checksum of downloaded file:            {actual}\nThe download was deleted. Run the command again; if it fails again, run `fm update` (the cask may have changed) or report it to the cask's maintainers",
        job.token,
        job.version
    )
}

async fn fetch_one(
    client: reqwest::Client,
    config: Arc<Config>,
    job: FetchJob,
    bars: Arc<Bars>,
) -> Result<Fetched> {
    if is_git(&job.url, &job.url_kwargs) {
        bail!(
            "{} downloads a git checkout ({}), which ferment does not support yet. Update ferment with `fm self-update` and try again later",
            job.token,
            job.url
        );
    }
    if let Some(expected) = &job.sha256
        && let Some(cached) = find_cached(&config, &job.url)
    {
        let path = cached.clone();
        let actual = tokio::task::spawn_blocking(move || sha256_file(&path))
            .await
            .context("hash a cached download")??;
        if &actual == expected {
            if job.quarantine {
                quarantine(&cached)?;
            }
            cask_symlink(&config, &job, &cached);
            return Ok(Fetched {
                path: cached,
                sha256: actual,
                from_cache: true,
            });
        }
        let _ = std::fs::remove_file(&cached);
    }
    std::fs::create_dir_all(config.paths.downloads()).with_context(|| {
        format!(
            "create the download cache {}. Check that you own it or set HOMEBREW_CACHE",
            config.paths.downloads().display()
        )
    })?;
    let mut last = None;
    for attempt in 0..3u32 {
        if attempt > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(500 << attempt)).await;
        }
        match download(&client, &config, &job, &bars).await {
            Ok((path, actual, resumed)) => {
                if job.quarantine {
                    quarantine(&path)?;
                }
                if let Some(expected) = &job.sha256
                    && *expected != actual
                {
                    let _ = std::fs::remove_file(&path);
                    let error = mismatch(&job, expected, &actual);
                    // The file at the URL may have changed since the first
                    // part was downloaded: get all of it again.
                    if resumed {
                        last = Some(error);
                        continue;
                    }
                    return Err(error);
                }
                cask_symlink(&config, &job, &path);
                return Ok(Fetched {
                    path,
                    sha256: actual,
                    from_cache: false,
                });
            }
            Err(Failure::Fatal(error)) => return Err(error),
            Err(Failure::Retry(error)) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| anyhow!("download {} did not run", job.token)))
}

/// Fetch every job concurrently. `on_done` runs as each finishes; results
/// come back in job order.
pub async fn fetch_all(
    config: &Config,
    jobs: Vec<FetchJob>,
    bars: Arc<Bars>,
    on_done: impl Fn(&FetchJob, &Result<Fetched>),
) -> Result<Vec<Result<Fetched>>> {
    let client = crate::http::download_client()?;
    let config = Arc::new(config.clone());
    let semaphore = Arc::new(tokio::sync::Semaphore::new(CONCURRENCY));
    let mut tasks = futures_util::stream::FuturesUnordered::new();
    for (position, job) in jobs.iter().cloned().enumerate() {
        let (client, config, semaphore, bars) = (
            client.clone(),
            config.clone(),
            semaphore.clone(),
            bars.clone(),
        );
        tasks.push(tokio::spawn(async move {
            let _permit = semaphore.acquire_owned().await;
            (position, fetch_one(client, config, job, bars).await)
        }));
    }
    let mut results: Vec<Option<Result<Fetched>>> = (0..jobs.len()).map(|_| None).collect();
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
    fn basenames_follow_brew() {
        assert_eq!(
            disposition_filename("attachment; filename=Rectangle2.0.5.dmg").as_deref(),
            Some("Rectangle2.0.5.dmg")
        );
        assert_eq!(
            disposition_filename(r#"attachment; filename="a b.zip"; filename*=UTF-8''a%20c.zip"#)
                .as_deref(),
            Some("a c.zip")
        );
        assert_eq!(
            url_basename("https://x/dl/Firefox%20162.0.dmg", false),
            "Firefox 162.0.dmg"
        );
        assert_eq!(
            url_basename("https://x/download?file=Tool.zip&v=2", false),
            "Tool.zip"
        );
        assert_eq!(
            url_basename("https://x/download?file=Tool.zip", true),
            "download"
        );
        assert_eq!(url_basename("https://x/api/latest/", false), "latest");
        assert_eq!(sanitize("../../evil"), "evil");
    }

    #[test]
    fn git_urls_are_detected() {
        let mut kwargs = Map::new();
        assert!(is_git("https://github.com/google/fonts.git", &kwargs));
        assert!(!is_git("https://x/a.zip", &kwargs));
        kwargs.insert("only_path".into(), "ofl/abeezee".into());
        assert!(is_git("https://x/a", &kwargs));
    }

    #[test]
    fn quarantine_value_shape() {
        let value = quarantine_value("0081");
        let parts: Vec<&str> = value.split(';').collect();
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0], "0081");
        assert_eq!(parts[2], "Homebrew Cask");
        assert_eq!(parts[3].len(), 36);
    }

    #[test]
    fn request_options_from_url_kwargs() {
        let client = reqwest::Client::new();
        let mut kwargs = Map::new();
        kwargs.insert("user_agent".into(), "fake".into());
        kwargs.insert("referer".into(), "https://ref/".into());
        kwargs.insert("cookies".into(), serde_json::json!({"a": "1", "b": "2"}));
        kwargs.insert("header".into(), serde_json::json!(["X-One: 1"]));
        let job = FetchJob {
            token: "t".into(),
            version: "1".into(),
            url: "https://x/a.zip".into(),
            sha256: None,
            url_kwargs: kwargs,
            quarantine: false,
        };
        let request = build_request(&client, &job).build().unwrap();
        let headers = request.headers();
        assert_eq!(headers["user-agent"], BROWSER_USER_AGENT);
        assert_eq!(headers["referer"], "https://ref/");
        assert_eq!(headers["cookie"], "a=1;b=2");
        assert_eq!(headers["x-one"], "1");
        assert_eq!(headers["accept-language"], "en");
    }
}
