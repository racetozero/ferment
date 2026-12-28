//! The file a download is written to until it is complete.
//!
//! It has brew's name (`downloads/<...>.incomplete`) and is held with brew's
//! download lock, so a stopped download continues where it ended, whichever
//! of the two tools started it. The checksum of the whole file still decides
//! whether the result is used.

use crate::config::Config;
use anyhow::{Context as _, Result};
use reqwest::{RequestBuilder, Response, StatusCode, header::RANGE};
use std::fs::File;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

pub struct Partial {
    pub path: PathBuf,
    file: File,
    /// `None` for a file only this process uses, which is never resumed.
    lock: Option<Lock>,
}

/// brew's download lock, `<locks>/<partial file name>.download.lock`.
struct Lock {
    path: PathBuf,
    _file: File,
}

impl Lock {
    /// `None` when another download holds the lock, or it cannot be created.
    fn take(config: &Config, partial: &Path) -> Option<Lock> {
        let name = partial.file_name()?.to_string_lossy();
        let path = config.paths.locks().join(format!("{name}.download.lock"));
        std::fs::create_dir_all(config.paths.locks()).ok()?;
        loop {
            let file = File::create(&path).ok()?;
            file.try_lock().ok()?;
            // The last holder deletes the lock file, perhaps after we opened
            // it: a lock on a deleted file protects nothing.
            let ours = file.metadata().ok()?.ino();
            if std::fs::metadata(&path).is_ok_and(|now| now.ino() == ours) {
                return Some(Lock { path, _file: file });
            }
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        // Before `_file` closes, so nobody can hold the lock yet.
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Partial {
    /// Open `downloads/<name>.incomplete` for appending. When the bytes there
    /// cannot be trusted to belong to this download (`resumable` is false),
    /// or another process is writing them, open a new file for this process.
    pub fn open(config: &Config, name: &str, resumable: bool) -> Result<Partial> {
        let downloads = config.paths.downloads();
        let shared = downloads.join(format!("{name}.incomplete"));
        let lock = resumable.then(|| Lock::take(config, &shared)).flatten();
        let path = match lock {
            Some(_) => shared,
            None => downloads.join(format!("{name}.{}.incomplete", std::process::id())),
        };
        let file = File::options()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| {
                format!(
                    "create {}. Check that you own the download cache or set HOMEBREW_CACHE",
                    path.display()
                )
            })?;
        if lock.is_none() {
            file.set_len(0)?;
        }
        Ok(Partial { path, file, lock })
    }

    /// A handle that appends to the file.
    pub fn writer(&self) -> std::io::Result<File> {
        self.file.try_clone()
    }

    /// Send `request` for the bytes the file does not have yet. Returns the
    /// response and how many bytes of the file come before its body; when the
    /// server cannot continue, the file is emptied and that is 0.
    pub async fn send(&self, request: RequestBuilder) -> Result<(Response, u64)> {
        let have = self.file.metadata()?.len();
        if have > 0
            && let Some(resume) = request.try_clone()
        {
            let response = resume
                .header(RANGE, format!("bytes={have}-"))
                .send()
                .await?;
            match response.status() {
                StatusCode::PARTIAL_CONTENT => return Ok((response, have)),
                StatusCode::RANGE_NOT_SATISFIABLE => {}
                status => {
                    if status.is_success() {
                        self.file.set_len(0)?;
                    }
                    return Ok((response, 0));
                }
            }
        }
        self.file.set_len(0)?;
        Ok((request.send().await?, 0))
    }

    /// Whether a running process still writes the partial file at `path`.
    pub fn in_use(config: &Config, path: &Path) -> bool {
        let pid = path
            .file_stem()
            .and_then(|stem| Path::new(stem).extension())
            .map(|pid| pid.to_string_lossy().into_owned())
            .unwrap_or_default();
        crate::install::process_alive(&pid) || Lock::take(config, path).is_none()
    }
}

impl Drop for Partial {
    fn drop(&mut self) {
        // Keep only what a later download can continue. After a completed
        // download the file has its final name, and there is nothing here.
        let empty = self.file.metadata().is_ok_and(|meta| meta.len() == 0);
        if self.lock.is_none() || empty {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cask::fetch::{FetchJob, Queue};
    use crate::config::{Paths, Platform};
    use crate::download::{BottleJob, cache_path, fetch_all_cached_first};
    use std::io::{BufRead as _, BufReader, Write as _};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    fn config(root: &Path) -> Config {
        let platform = Platform::detect();
        let paths = Paths::resolve(&platform, |name| match name {
            "FERMENT_PREFIX" => Some(root.join("prefix")),
            "HOMEBREW_CACHE" => Some(root.join("cache")),
            _ => None,
        });
        std::fs::create_dir_all(paths.downloads()).unwrap();
        Config { platform, paths }
    }

    #[derive(Default)]
    struct Server {
        url: String,
        /// The first byte each request asked for, in order.
        starts: Mutex<Vec<usize>>,
        open: AtomicUsize,
    }

    /// Serve `body` with range support. The first `cut` responses end halfway.
    /// Each response waits until `together` requests are open at once.
    fn serve(body: Vec<u8>, cut: usize, together: usize) -> Arc<Server> {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let server = Arc::new(Server {
            url: format!("http://{}", listener.local_addr().unwrap()),
            ..Server::default()
        });
        let shared = server.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let (mut stream, body, server) = (stream.unwrap(), body.clone(), shared.clone());
                std::thread::spawn(move || {
                    let start = BufReader::new(&stream)
                        .lines()
                        .map_while(Result::ok)
                        .take_while(|line| !line.is_empty())
                        .find_map(|line| {
                            let line = line.to_ascii_lowercase();
                            let range = line.strip_prefix("range: bytes=")?;
                            range.trim_end_matches('-').parse::<usize>().ok()
                        })
                        .unwrap_or(0);
                    let request = {
                        let mut starts = server.starts.lock().unwrap();
                        starts.push(start);
                        starts.len()
                    };
                    server.open.fetch_add(1, Ordering::SeqCst);
                    let waiting = Instant::now();
                    while server.open.load(Ordering::SeqCst) < together {
                        if waiting.elapsed() > Duration::from_secs(5) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    let (status, rest) = match body.get(start..) {
                        Some([]) | None => ("416 Range Not Satisfiable", &[][..]),
                        Some(rest) if start > 0 => ("206 Partial Content", rest),
                        Some(rest) => ("200 OK", rest),
                    };
                    let sent = if request <= cut {
                        rest.len() / 2
                    } else {
                        rest.len()
                    };
                    let _ = write!(
                        stream,
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        rest.len()
                    );
                    let _ = stream.write_all(&rest[..sent]);
                });
            }
        });
        server
    }

    fn cask(server: &Server, body: &[u8]) -> FetchJob {
        FetchJob {
            token: "app".to_owned(),
            version: "1".to_owned(),
            url: format!("{}/app.zip", server.url),
            sha256: Some(crate::sha256_hex(body)),
            url_kwargs: serde_json::Map::new(),
            quarantine: false,
        }
    }

    fn bottle(server: &Server, body: &[u8]) -> BottleJob {
        BottleJob {
            name: "a".to_owned(),
            pkg_version: "1".to_owned(),
            sha256: crate::sha256_hex(body),
            urls: vec![format!("{}/a.tar.gz", server.url)],
            manifest: None,
            verify: false,
            file_name: "a--1.tar.gz".to_owned(),
            extra_needles: Vec::new(),
            store_key: None,
        }
    }

    fn bottle_archive() -> Vec<u8> {
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::none(),
        ));
        let data = vec![b'x'; 300_000];
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "a/1/x", &data[..])
            .unwrap();
        builder.into_inner().unwrap().finish().unwrap()
    }

    /// Download one cask, and check that only the finished file is left.
    fn fetch_cask(config: &Config, job: FetchJob, body: &[u8]) {
        let mut casks = Queue {
            jobs: vec![job],
            quiet: true,
            ..Queue::default()
        };
        fetch_all_cached_first(
            config,
            Vec::new(),
            &config.paths.temp,
            &mut casks,
            |_, _| {},
        )
        .unwrap();
        let fetched = casks.results.remove(0).unwrap();
        assert_eq!(std::fs::read(&fetched.path).unwrap(), body);
        assert_eq!(
            std::fs::read_dir(config.paths.downloads()).unwrap().count(),
            1
        );
    }

    fn cask_partial(config: &Config, job: &FetchJob) -> PathBuf {
        let name = format!("{}.incomplete", crate::sha256_hex(job.url.as_bytes()));
        config.paths.downloads().join(name)
    }

    #[test]
    fn a_cask_continues_the_partial_file_of_an_earlier_run() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let body = b"0123456789".repeat(1000);
        let server = serve(body.clone(), 0, 1);
        let job = cask(&server, &body);
        std::fs::write(cask_partial(&config, &job), &body[..4000]).unwrap();
        fetch_cask(&config, job, &body);
        assert_eq!(*server.starts.lock().unwrap(), [4000]);
    }

    #[test]
    fn a_partial_file_that_does_not_fit_is_downloaded_again() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let body = b"0123456789".repeat(1000);
        // Other content, then more bytes than the whole file has.
        for (size, starts) in [(4000, vec![4000, 0]), (20_000, vec![20_000, 0])] {
            let server = serve(body.clone(), 0, 1);
            let job = cask(&server, &body);
            std::fs::write(cask_partial(&config, &job), vec![b'?'; size]).unwrap();
            fetch_cask(&config, job, &body);
            assert_eq!(*server.starts.lock().unwrap(), starts);
            std::fs::remove_dir_all(config.paths.downloads()).unwrap();
            std::fs::create_dir_all(config.paths.downloads()).unwrap();
        }
    }

    #[test]
    fn a_cask_without_a_checksum_never_continues() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let body = b"0123456789".repeat(1000);
        let server = serve(body.clone(), 0, 1);
        let mut job = cask(&server, &body);
        job.sha256 = None;
        let partial = cask_partial(&config, &job);
        std::fs::write(&partial, &body[..4000]).unwrap();
        let mut casks = Queue {
            jobs: vec![job],
            quiet: true,
            ..Queue::default()
        };
        fetch_all_cached_first(&config, Vec::new(), dir.path(), &mut casks, |_, _| {}).unwrap();
        let fetched = casks.results.remove(0).unwrap();
        assert_eq!(std::fs::read(fetched.path).unwrap(), body);
        assert_eq!(*server.starts.lock().unwrap(), [0]);
    }

    #[test]
    fn a_partial_file_another_download_writes_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let first = Partial::open(&config, "x", true).unwrap();
        first.writer().unwrap().write_all(b"abc").unwrap();
        assert!(Partial::in_use(&config, &first.path));
        let second = Partial::open(&config, "x", true).unwrap();
        assert_ne!(first.path, second.path);
        let (first, second) = {
            let paths = (first.path.clone(), second.path.clone());
            drop((first, second));
            paths
        };
        assert_eq!(std::fs::read(&first).unwrap(), b"abc");
        assert!(!second.exists());
        assert!(!Partial::in_use(&config, &first));
        assert_eq!(std::fs::read_dir(config.paths.locks()).unwrap().count(), 0);
    }

    #[test]
    fn a_bottle_whose_connection_breaks_continues_and_unpacks() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let body = bottle_archive();
        let server = serve(body.clone(), 1, 1);
        let job = bottle(&server, &body);
        let staging = dir.path().join("staging");
        let mut casks = Queue::default();
        let staged =
            fetch_all_cached_first(&config, vec![job.clone()], &staging, &mut casks, |_, _| {})
                .unwrap()
                .remove(0)
                .unwrap();
        assert_eq!(
            std::fs::read(staged.keg_dir.join("x")).unwrap().len(),
            300_000
        );
        let cached = cache_path(&config, &job.urls[0], &job.file_name);
        assert_eq!(std::fs::read(cached).unwrap(), body);
        let starts = server.starts.lock().unwrap();
        assert_eq!(starts.len(), 2);
        assert!(starts[1] > 0, "the second request started from zero");
    }

    #[test]
    fn bottles_and_casks_download_at_the_same_time() {
        let dir = tempfile::tempdir().unwrap();
        let config = config(dir.path());
        let body = bottle_archive();
        let server = serve(body.clone(), 0, 2);
        let mut casks = Queue {
            jobs: vec![cask(&server, &body)],
            quiet: true,
            ..Queue::default()
        };
        let staging = dir.path().join("staging");
        let bottles = fetch_all_cached_first(
            &config,
            vec![bottle(&server, &body)],
            &staging,
            &mut casks,
            |_, _| {},
        )
        .unwrap();
        assert!(bottles[0].is_ok());
        assert!(casks.results[0].is_ok());
        assert_eq!(server.starts.lock().unwrap().len(), 2);
    }
}
