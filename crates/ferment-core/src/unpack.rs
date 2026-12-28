//! Streaming tar.gz extraction that hashes, decompresses, writes and scans
//! for relocation candidates in a single pass over the bytes.

use anyhow::{Context as _, Result, bail};
use sha2::{Digest as _, Sha256};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Component, Path, PathBuf};

/// A reader that hashes everything read through it.
pub struct HashingReader<R> {
    inner: R,
    hasher: Sha256,
}

impl<R: Read> HashingReader<R> {
    pub fn new(inner: R) -> HashingReader<R> {
        HashingReader {
            inner,
            hasher: Sha256::new(),
        }
    }

    /// Read to the end (so trailing bytes after the tar end are hashed too)
    /// and return the hex digest.
    pub fn finish(mut self) -> io::Result<String> {
        let mut sink = [0u8; 64 * 1024];
        while self.read(&mut sink)? > 0 {}
        Ok(crate::hex(&self.hasher.finalize()))
    }
}

impl<R: Read> Read for HashingReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.hasher.update(&buf[..read]);
        Ok(read)
    }
}

/// What the extractor found.
#[derive(Debug, Default)]
pub struct Unpacked {
    /// Paths (relative to the extraction root) of regular files that contain
    /// one of the needles or start with Mach-O or ELF magic.
    pub candidates: Vec<PathBuf>,
    pub files: u64,
    /// Hard links the archive created, as `(existing file, new name)` pairs
    /// relative to the extraction root, in archive order.
    pub hard_links: Vec<(PathBuf, PathBuf)>,
}

fn is_binary_magic(head: &[u8]) -> bool {
    matches!(
        head.get(..4),
        Some(
            [0xcf, 0xfa, 0xed, 0xfe]
                | [0xce, 0xfa, 0xed, 0xfe]
                | [0xca, 0xfe, 0xba, 0xbe]
                | [0xca, 0xfe, 0xba, 0xbf]
                | [0x7f, b'E', b'L', b'F']
        )
    )
}

/// Reject absolute paths and `..` so an archive cannot write outside `root`.
fn safe_relative(path: &Path) -> Result<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => out.push(part),
            Component::CurDir => {}
            _ => bail!(
                "the archive contains the unsafe path {} (absolute or with `..`). The download may be corrupt or malicious; run `fm cleanup` and try again",
                path.display()
            ),
        }
    }
    Ok(out)
}

/// Reject a path whose parent directories include a symlink this archive
/// created, so no entry is written (or linked) through a symlink that could
/// point outside the extraction root.
fn check_no_symlink_parent(
    path: &Path,
    symlinks: &std::collections::HashSet<PathBuf>,
) -> Result<()> {
    let mut prefix = PathBuf::new();
    let mut components = path.components().peekable();
    while let Some(component) = components.next() {
        prefix.push(component);
        if components.peek().is_some() && symlinks.contains(&prefix) {
            bail!(
                "the archive writes {} through its own symlink {}. The download may be corrupt or malicious; run `fm cleanup` and try again",
                path.display(),
                prefix.display()
            );
        }
    }
    Ok(())
}

/// Files up to this size are read whole and handed to the writer threads;
/// larger files are written by the reading thread in `CHUNK`-sized pieces.
const PARALLEL_FILE_MAX: u64 = 1 << 20;
/// Files queued for the writer threads of one archive at most.
const QUEUED_FILES: usize = 8;
/// Bytes queued for writer threads across all archives extracting at once
/// (several bottles unpack in parallel).
const QUEUED_BYTES: u64 = 8 << 20;

/// Bytes currently queued against `QUEUED_BYTES`.
static QUEUED: (std::sync::Mutex<u64>, std::sync::Condvar) =
    (std::sync::Mutex::new(0), std::sync::Condvar::new());

/// Wait until `bytes` more fit in `QUEUED_BYTES`. Never waits while nothing
/// is queued, so one file always proceeds.
fn reserve_queue(bytes: u64) {
    let (lock, freed) = &QUEUED;
    let mut queued = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    while *queued > 0 && *queued + bytes > QUEUED_BYTES {
        queued = freed
            .wait(queued)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
    }
    *queued += bytes;
}

fn release_queue(bytes: u64) {
    let (lock, freed) = &QUEUED;
    let mut queued = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    *queued = queued.saturating_sub(bytes);
    freed.notify_all();
}
/// Read size for files written by the reading thread.
const CHUNK: usize = 128 * 1024;
/// Small-file bytes the reading thread writes itself before it starts the
/// writer threads, so small archives need no threads and no queue.
const INLINE_BYTES: u64 = 4 << 20;

/// One regular file for a writer thread.
struct WriteJob {
    relative: PathBuf,
    target: PathBuf,
    data: Vec<u8>,
    mode: u32,
    mtime: Option<u64>,
    /// Bytes reserved with `reserve_queue`, released once written.
    reserved: u64,
}

/// What each writer thread reports when the archive ends.
#[derive(Default)]
struct WriterResult {
    candidates: Vec<PathBuf>,
    files: u64,
    error: Option<anyhow::Error>,
}

/// Create a regular file for writing without ever following a symlink: an
/// existing entry at `target` (from a duplicate archive member) is removed
/// first, so a link the archive made cannot redirect the write.
fn create_file(target: &Path, mode: u32) -> Result<File> {
    let open = || {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode | 0o200)
            .open(target)
    };
    match open() {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            fs::remove_file(target).with_context(|| format!("replace {}", target.display()))?;
            open()
        }
        other => other,
    }
    .with_context(|| format!("create {}", target.display()))
}

/// Restore the archive's mode (when it lacks owner write) and mtime.
fn finish_file(file: &File, mode: u32, mtime: Option<u64>) -> Result<()> {
    if mode & 0o200 == 0 {
        let mut permissions = file.metadata()?.permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, mode);
        file.set_permissions(permissions)?;
    }
    if let Some(mtime) = mtime {
        let _ = file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(mtime));
    }
    Ok(())
}

/// Write one small file with its mode and mtime.
fn write_job(job: &WriteJob) -> Result<()> {
    let mut file = create_file(&job.target, job.mode)?;
    file.write_all(&job.data)
        .with_context(|| format!("write {}", job.target.display()))?;
    finish_file(&file, job.mode, job.mtime)
}

/// Extract a tar stream (already decompressed) into `root`.
///
/// One thread reads the archive in order, creates directories and links, and
/// writes large files itself. Once small files add up to `INLINE_BYTES`, a few
/// writer threads start and the rest of the small files go to them through a
/// bounded queue, so file creation overlaps decompression while memory stays
/// at a few MiB whatever the archive size.
///
/// `needles` are byte strings (such as `@@HOMEBREW_`) whose presence marks a
/// file for relocation. `with_magic` also marks every Mach-O/ELF file. The
/// returned candidates are sorted.
pub fn untar(
    reader: impl Read,
    root: &Path,
    needles: &[&[u8]],
    with_magic: bool,
) -> Result<Unpacked> {
    let finders: Vec<memchr::memmem::Finder<'_>> =
        needles.iter().map(memchr::memmem::Finder::new).collect();
    let matches = |data: &[u8], first: bool| {
        (first && with_magic && is_binary_magic(data))
            || finders.iter().any(|finder| finder.find(data).is_some())
    };
    // Two writers keep file creation ahead of one inflating reader; more
    // only add thread memory (measured on Linux: 0.4-1 MB per install).
    let writers = std::thread::available_parallelism().map_or(2, |n| n.get().min(2));
    let (sender, receiver) = std::sync::mpsc::sync_channel::<WriteJob>(QUEUED_FILES);
    let receiver = std::sync::Mutex::new(receiver);
    let failed = std::sync::atomic::AtomicBool::new(false);

    std::thread::scope(|scope| -> Result<Unpacked> {
        let spawn_writer = || {
            scope.spawn(|| {
                let mut result = WriterResult::default();
                loop {
                    let job = match receiver.lock() {
                        Ok(receiver) => receiver.recv(),
                        Err(_) => break,
                    };
                    let Ok(job) = job else { break };
                    // After a failure keep draining, so the reader never
                    // blocks on a full queue, but write nothing more.
                    if result.error.is_some() {
                        release_queue(job.reserved);
                        continue;
                    }
                    let written = write_job(&job);
                    release_queue(job.reserved);
                    match written {
                        Ok(()) => {
                            result.files += 1;
                            if matches(&job.data, true) {
                                result.candidates.push(job.relative);
                            }
                        }
                        Err(error) => {
                            failed.store(true, std::sync::atomic::Ordering::Relaxed);
                            result.error = Some(error);
                        }
                    }
                }
                result
            })
        };
        let mut workers = Vec::new();

        let read = (|| -> Result<(Unpacked, Vec<(PathBuf, PathBuf)>)> {
            let overlap = needles
                .iter()
                .map(|n| n.len())
                .max()
                .unwrap_or(1)
                .saturating_sub(1);
            let mut archive = tar::Archive::new(reader);
            let mut out = Unpacked::default();
            let mut buffer: Vec<u8> = Vec::new();
            let mut inline_bytes = 0u64;
            let mut created_dirs: std::collections::HashSet<PathBuf> =
                std::collections::HashSet::new();
            created_dirs.insert(root.to_path_buf());
            let mut symlinks: std::collections::HashSet<PathBuf> = std::collections::HashSet::new();
            // Hard links wait until every file is written: their source may
            // still be queued for a writer thread.
            let mut hard_links: Vec<(PathBuf, PathBuf)> = Vec::new();

            for entry in archive.entries().context("read the tar archive")? {
                if failed.load(std::sync::atomic::Ordering::Relaxed) {
                    break;
                }
                let mut entry = entry.context("read a tar entry")?;
                let relative = safe_relative(&entry.path().context("read a tar entry path")?)?;
                if relative.as_os_str().is_empty() {
                    continue;
                }
                check_no_symlink_parent(&relative, &symlinks)?;
                let target = root.join(&relative);
                let header = entry.header();
                let mode = header.mode().unwrap_or(0o644) & 0o7777;
                let mtime = header.mtime().ok();
                let size = header.size().unwrap_or(0);
                let kind = header.entry_type();
                if let Some(parent) = target.parent()
                    && !created_dirs.contains(parent)
                {
                    fs::create_dir_all(parent)
                        .with_context(|| format!("create {}", parent.display()))?;
                    created_dirs.insert(parent.to_path_buf());
                }
                match kind {
                    tar::EntryType::Directory => {
                        if created_dirs.insert(target.clone()) {
                            match fs::create_dir(&target) {
                                Ok(()) => {}
                                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                                Err(error) => {
                                    return Err(error)
                                        .with_context(|| format!("create {}", target.display()));
                                }
                            }
                        }
                        // Directories keep their default mode; a read-only
                        // directory would block writing its children.
                    }
                    tar::EntryType::Symlink => {
                        let link = entry
                            .link_name()
                            .context("read a symlink target")?
                            .context("a symlink entry has no target")?
                            .into_owned();
                        let _ = fs::remove_file(&target);
                        symlinks.insert(relative.clone());
                        std::os::unix::fs::symlink(&link, &target)
                            .with_context(|| format!("create the symlink {}", target.display()))?;
                    }
                    tar::EntryType::Link => {
                        let link = entry
                            .link_name()
                            .context("read a hard link target")?
                            .context("a hard link entry has no target")?
                            .into_owned();
                        let link_relative = safe_relative(&link)?;
                        check_no_symlink_parent(&link_relative, &symlinks)?;
                        if symlinks.contains(&link_relative) {
                            bail!(
                                "the archive hard-links {} to its own symlink {}. The download may be corrupt or malicious; run `fm cleanup` and try again",
                                relative.display(),
                                link_relative.display()
                            );
                        }
                        hard_links.push((link_relative, relative));
                    }
                    tar::EntryType::Regular | tar::EntryType::Continuous => {
                        // A file queued for a writer thread does not replace
                        // the link until it is written, so a later entry
                        // could still be written through it. Bottles never
                        // do this; refuse it.
                        if symlinks.contains(&relative) {
                            bail!(
                                "the archive writes the file {} over its own symlink. The download may be corrupt or malicious; run `fm cleanup` and try again",
                                relative.display()
                            );
                        }
                        let small = size <= PARALLEL_FILE_MAX;
                        if small && (!workers.is_empty() || inline_bytes + size > INLINE_BYTES) {
                            if workers.is_empty() {
                                workers.extend((0..writers).map(|_| spawn_writer()));
                            }
                            reserve_queue(size);
                            let mut data = Vec::with_capacity(size as usize);
                            if let Err(error) = entry.read_to_end(&mut data) {
                                release_queue(size);
                                return Err(error).with_context(|| {
                                    format!("read {} from the archive", relative.display())
                                });
                            }
                            let job = WriteJob {
                                relative,
                                target,
                                data,
                                mode,
                                mtime,
                                reserved: size,
                            };
                            if let Err(std::sync::mpsc::SendError(job)) = sender.send(job) {
                                release_queue(job.reserved);
                                break;
                            }
                            continue;
                        }
                        if small {
                            inline_bytes += size;
                        }
                        buffer.resize(CHUNK, 0);
                        let mut file = create_file(&target, mode)?;
                        let mut matched = false;
                        let mut first = true;
                        let mut carry = 0usize;
                        loop {
                            let read = entry.read(&mut buffer[carry..]).with_context(|| {
                                format!("read {} from the archive", relative.display())
                            })?;
                            if read == 0 {
                                break;
                            }
                            if !matched && matches(&buffer[..carry + read], first) {
                                matched = true;
                            }
                            first = false;
                            file.write_all(&buffer[carry..carry + read])
                                .with_context(|| format!("write {}", target.display()))?;
                            // Keep the tail so a needle split across reads is found.
                            let keep = overlap.min(carry + read);
                            buffer.copy_within(carry + read - keep..carry + read, 0);
                            carry = keep;
                        }
                        finish_file(&file, mode, mtime)?;
                        out.files += 1;
                        if matched {
                            out.candidates.push(relative);
                        }
                    }
                    // Character devices, FIFOs and extension headers do not
                    // appear in bottles; skip them rather than fail.
                    _ => {}
                }
            }
            Ok((out, hard_links))
        })();
        drop(sender);

        let mut first_error = None;
        let mut out = Unpacked::default();
        for worker in workers {
            let result = worker.join().unwrap_or_else(|_| WriterResult {
                error: Some(anyhow::anyhow!("a file writer thread stopped unexpectedly")),
                ..WriterResult::default()
            });
            out.files += result.files;
            out.candidates.extend(result.candidates);
            if first_error.is_none() {
                first_error = result.error;
            }
        }
        let (read_out, hard_links) = read?;
        if let Some(error) = first_error {
            return Err(error);
        }
        for (source, name) in &hard_links {
            let target = root.join(name);
            let _ = fs::remove_file(&target);
            fs::hard_link(root.join(source), &target)
                .with_context(|| format!("create the hard link {}", target.display()))?;
        }
        out.hard_links = hard_links;
        out.files += read_out.files;
        out.candidates.extend(read_out.candidates);
        out.candidates.sort();
        Ok(out)
    })
}

/// Unpack a cached archive into `root`, streaming it through the same
/// extractor as downloads, and verify its sha256. On a mismatch the caller
/// removes what was written (it is in the staging directory).
pub fn unpack_file(path: &Path, sha256: &str, root: &Path, needles: &[&[u8]]) -> Result<Unpacked> {
    let file = File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut reader = HashingReader::new(io::BufReader::with_capacity(64 * 1024, file));
    let unpacked = untar(
        flate2::read::GzDecoder::new(&mut reader),
        root,
        needles,
        true,
    );
    let actual = reader
        .finish()
        .with_context(|| format!("read {}", path.display()))?;
    if actual != sha256 {
        bail!(
            "the cached file {} has sha256 {actual}, expected {sha256}. It is corrupt; ferment will download it again",
            path.display()
        );
    }
    unpacked
}

/// `tar -x --no-same-owner -f <archive> -C <dest>`, done natively. Minimal
/// Linux systems have `tar` but not the `xz`, `bzip2` and `zstd` programs it
/// runs for compressed archives, so the compression is detected from the
/// first bytes and decoded here. Entries that would land outside `dest` are
/// skipped, as GNU tar refuses them.
pub fn extract_tar(archive: &Path, dest: &Path) -> Result<()> {
    let mut file = File::open(archive).with_context(|| format!("open {}", archive.display()))?;
    let mut magic = [0u8; 6];
    let read = file.read(&mut magic)?;
    let file = io::BufReader::new(File::open(archive)?);
    let name = archive.display();
    let reader: Box<dyn Read> = match &magic[..read] {
        [0x1f, 0x8b, ..] => Box::new(flate2::read::MultiGzDecoder::new(file)),
        [0xfd, b'7', b'z', b'X', b'Z', 0] => Box::new(lzma_rust2::XzReader::new(file, true)),
        [b'B', b'Z', b'h', ..] => Box::new(bzip2::read::MultiBzDecoder::new(file)),
        [0x28, 0xb5, 0x2f, 0xfd, ..] => Box::new(
            ruzstd::decoding::StreamingDecoder::new(file)
                .map_err(|error| anyhow::anyhow!("{error}"))
                .with_context(|| format!("read the zstd archive {name}. The download may be damaged; delete it with `fm cleanup` and try again"))?,
        ),
        [0x5d, 0, 0, ..] => bail!(
            "{name} is an LZMA-compressed tar archive, which ferment cannot extract. Report the formula or cask that uses it"
        ),
        _ => Box::new(file),
    };
    let mut tar = tar::Archive::new(reader);
    tar.set_preserve_permissions(true);
    tar.set_preserve_mtime(true);
    tar.set_overwrite(true);
    tar.set_unpack_xattrs(false);
    tar.unpack(dest).with_context(|| {
        format!(
            "extract {name} into {}. The download may be damaged; delete it with `fm cleanup` and try again",
            dest.display()
        )
    })
}

#[cfg(test)]
mod extract_tar_tests {
    use super::*;

    /// Every compression brew's tar strategy handles decodes natively; modes
    /// and symlinks survive, and an entry that climbs out of `dest` is skipped.
    #[test]
    fn extracts_every_compression_natively() {
        let mut builder = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_size(10);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(&mut header, "pkg/bin/tool", &b"#!/bin/sh\n"[..])
            .unwrap();
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(tar::EntryType::Symlink);
        link.set_size(0);
        builder
            .append_link(&mut link, "pkg/tool", "bin/tool")
            .unwrap();
        let mut evil = tar::Header::new_gnu();
        evil.set_size(1);
        evil.set_mode(0o644);
        // `append_data` refuses `..`, so write the name into the header.
        evil.as_gnu_mut().unwrap().name[..9].copy_from_slice(b"../escape");
        evil.set_cksum();
        builder.append(&evil, &b"x"[..]).unwrap();
        let tar = builder.into_inner().unwrap();

        let gz = {
            let mut encoder =
                flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
            encoder.write_all(&tar).unwrap();
            encoder.finish().unwrap()
        };
        let xz = {
            let mut writer =
                lzma_rust2::XzWriter::new(Vec::new(), lzma_rust2::XzOptions::with_preset(1))
                    .unwrap();
            writer.write_all(&tar).unwrap();
            writer.finish().unwrap()
        };
        let bz2 = {
            let mut encoder = bzip2::write::BzEncoder::new(Vec::new(), bzip2::Compression::fast());
            encoder.write_all(&tar).unwrap();
            encoder.finish().unwrap()
        };
        let zst = ruzstd::encoding::compress_to_vec(
            &tar[..],
            ruzstd::encoding::CompressionLevel::Fastest,
        );

        let tmp = tempfile::tempdir().unwrap();
        for (name, bytes) in [
            ("t.tar", &tar),
            ("t.tar.gz", &gz),
            ("t.tar.xz", &xz),
            ("t.tar.bz2", &bz2),
            ("t.tar.zst", &zst),
        ] {
            let archive = tmp.path().join(name);
            fs::write(&archive, bytes).unwrap();
            let dest = tmp.path().join(format!("out-{name}"));
            fs::create_dir_all(&dest).unwrap();
            extract_tar(&archive, &dest).unwrap();
            assert_eq!(
                fs::read(dest.join("pkg/bin/tool")).unwrap(),
                b"#!/bin/sh\n",
                "{name}"
            );
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(dest.join("pkg/bin/tool"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o111, 0o111, "{name}");
            assert_eq!(
                fs::read_link(dest.join("pkg/tool")).unwrap(),
                Path::new("bin/tool")
            );
            assert!(!tmp.path().join("escape").exists(), "{name}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tarball(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        for (path, data, mode) in entries {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(*mode);
            header.set_mtime(1_700_000_000);
            header.set_cksum();
            builder.append_data(&mut header, path, *data).unwrap();
        }
        builder.into_inner().unwrap()
    }

    #[test]
    fn unpack_file_extracts_and_checks_the_sha256() {
        use std::io::Write as _;
        let data = tarball(&[
            ("a/1/bin/x", b"@@HOMEBREW_PREFIX@@", 0o555),
            ("a/1/share/y", b"plain", 0o444),
        ]);
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(&data).unwrap();
        let bytes = encoder.finish().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.tar.gz");
        fs::write(&path, &bytes).unwrap();
        let sha = crate::sha256_hex(&bytes);
        let root = dir.path().join("out");
        let unpacked = unpack_file(&path, &sha, &root, &[b"@@HOMEBREW_"]).unwrap();
        assert_eq!(unpacked.candidates, vec![PathBuf::from("a/1/bin/x")]);
        assert_eq!(unpacked.files, 2);
        assert_eq!(fs::read(root.join("a/1/share/y")).unwrap(), b"plain");
        let error = unpack_file(&path, &"0".repeat(64), &dir.path().join("bad"), &[])
            .unwrap_err()
            .to_string();
        assert!(error.contains("is corrupt"), "{error}");
    }

    #[test]
    fn large_files_are_scanned_across_chunks_and_hard_links_wait_for_their_source() {
        // Larger than PARALLEL_FILE_MAX, with the needle split across the
        // CHUNK boundary, so the reading thread writes it in pieces.
        let mut large = vec![b'x'; (PARALLEL_FILE_MAX as usize) + CHUNK];
        let at = CHUNK - 4;
        large[at..at + 11].copy_from_slice(b"@@HOMEBREW_");
        let mut builder = tar::Builder::new(Vec::new());
        for (path, data) in [("k/1/lib/big", &large[..]), ("k/1/lib/small", &b"tiny"[..])] {
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder.append_data(&mut header, path, data).unwrap();
        }
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(tar::EntryType::Link);
        link.set_size(0);
        link.set_cksum();
        builder
            .append_link(&mut link, "k/1/lib/small-again", "k/1/lib/small")
            .unwrap();
        let data = builder.into_inner().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let unpacked = untar(&data[..], dir.path(), &[b"@@HOMEBREW_"], false).unwrap();
        assert_eq!(unpacked.candidates, vec![PathBuf::from("k/1/lib/big")]);
        assert_eq!(unpacked.files, 2);
        assert_eq!(fs::read(dir.path().join("k/1/lib/big")).unwrap(), large);
        assert_eq!(
            fs::read(dir.path().join("k/1/lib/small-again")).unwrap(),
            b"tiny"
        );
    }

    #[test]
    fn small_files_past_the_inline_limit_go_to_the_writer_threads() {
        // Enough small files to pass INLINE_BYTES, so most are written by the
        // writer threads; every tenth one carries a needle.
        let body = vec![b'.'; 512 * 1024];
        let mut marked = body.clone();
        marked[1000..1011].copy_from_slice(b"@@HOMEBREW_");
        let count = (INLINE_BYTES as usize / body.len()) * 3;
        let names: Vec<String> = (0..count).map(|i| format!("k/1/share/f{i:03}")).collect();
        let entries: Vec<(&str, &[u8], u32)> = names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let data: &[u8] = if i % 10 == 0 { &marked } else { &body };
                (name.as_str(), data, 0o444)
            })
            .collect();
        let data = tarball(&entries);
        let dir = tempfile::tempdir().unwrap();
        let unpacked = untar(&data[..], dir.path(), &[b"@@HOMEBREW_"], false).unwrap();
        assert_eq!(unpacked.files, count as u64);
        let expected: Vec<PathBuf> = (0..count)
            .filter(|i| i % 10 == 0)
            .map(|i| PathBuf::from(format!("k/1/share/f{i:03}")))
            .collect();
        assert_eq!(unpacked.candidates, expected);
        use std::os::unix::fs::PermissionsExt as _;
        let last = dir.path().join(format!("k/1/share/f{:03}", count - 1));
        assert_eq!(fs::read(&last).unwrap(), body);
        assert_eq!(
            fs::metadata(&last).unwrap().permissions().mode() & 0o777,
            0o444
        );
    }

    #[test]
    fn untar_finds_candidates_and_keeps_modes() {
        let mut big = vec![b'x'; 300 * 1024];
        // Needle split across the 256 KiB read boundary.
        big[256 * 1024 - 5..256 * 1024 + 6].copy_from_slice(b"@@HOMEBREW_");
        let data = tarball(&[
            (
                "foo/1.0/bin/tool",
                b"#!/bin/sh\necho @@HOMEBREW_PREFIX@@\n",
                0o555,
            ),
            ("foo/1.0/share/plain.txt", b"nothing here", 0o444),
            ("foo/1.0/lib/big.dat", &big, 0o644),
        ]);
        let dir = tempfile::tempdir().unwrap();
        let out = untar(&data[..], dir.path(), &[b"@@HOMEBREW_"], true).unwrap();
        let mut found: Vec<_> = out
            .candidates
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        found.sort();
        assert_eq!(found, ["foo/1.0/bin/tool", "foo/1.0/lib/big.dat"]);
        use std::os::unix::fs::PermissionsExt as _;
        let mode = fs::metadata(dir.path().join("foo/1.0/share/plain.txt"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o444);
        let mtime = fs::metadata(dir.path().join("foo/1.0/bin/tool"))
            .unwrap()
            .modified()
            .unwrap();
        assert_eq!(
            mtime,
            std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000)
        );
    }

    #[test]
    fn rejects_parent_paths() {
        let mut header = tar::Header::new_gnu();
        header.set_size(1);
        header.set_mode(0o644);
        // `append_data` refuses `..`, so write the name directly.
        header.as_gnu_mut().unwrap().name[..9].copy_from_slice(b"../escape");
        header.set_cksum();
        let mut builder = tar::Builder::new(Vec::new());
        builder.append(&header, &b"x"[..]).unwrap();
        let data = builder.into_inner().unwrap();
        let dir = tempfile::tempdir().unwrap();
        assert!(untar(&data[..], dir.path(), &[], false).is_err());
    }
}

#[cfg(test)]
mod bench {
    /// `FERMENT_BENCH_BOTTLE=<file.tar.gz> cargo nextest run --release -p ferment-core --run-ignored only --no-capture stage_timings`
    #[test]
    #[ignore = "benchmark; needs FERMENT_BENCH_BOTTLE"]
    fn stage_timings() {
        use std::io::Read as _;
        let Ok(path) = std::env::var("FERMENT_BENCH_BOTTLE") else {
            return;
        };
        let bytes = std::fs::read(&path).unwrap();
        for _ in 0..3 {
            let started = std::time::Instant::now();
            let mut sink = Vec::with_capacity(64 << 20);
            flate2::read::GzDecoder::new(&bytes[..])
                .read_to_end(&mut sink)
                .unwrap();
            let inflate = started.elapsed();
            let started = std::time::Instant::now();
            let _ = <sha2::Sha256 as sha2::Digest>::digest(&bytes);
            let hash = started.elapsed();
            let dir = tempfile::tempdir().unwrap();
            let started = std::time::Instant::now();
            super::untar(&sink[..], dir.path(), &[b"@@HOMEBREW_"], true).unwrap();
            let untar = started.elapsed();
            let dir2 = tempfile::tempdir().unwrap();
            let started = std::time::Instant::now();
            super::unpack_file(
                std::path::Path::new(&path),
                &crate::sha256_hex(&bytes),
                dir2.path(),
                &[b"@@HOMEBREW_"],
            )
            .unwrap();
            let total = started.elapsed();
            eprintln!(
                "inflate {inflate:.1?} ({} MB) sha256 {hash:.1?} untar-from-memory {untar:.1?} full {total:.1?}",
                sink.len() >> 20
            );
        }
    }
}

#[cfg(test)]
mod symlink_escape_tests {
    fn escaping_archive() -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(tar::EntryType::Symlink);
        link.set_size(0);
        link.set_cksum();
        builder.append_link(&mut link, "a/1/x", "/tmp").unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_size(3);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "a/1/x/escaped", &b"bad"[..])
            .unwrap();
        builder.into_inner().unwrap()
    }

    #[test]
    fn streaming_and_memory_extraction_refuse_writes_through_archive_symlinks() {
        let data = escaping_archive();
        let dir = tempfile::tempdir().unwrap();
        let error = super::untar(&data[..], dir.path(), &[], false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("through its own symlink"), "{error}");
        assert!(!std::path::Path::new("/tmp/escaped").exists());
    }

    /// An archive that makes `a/1/x` a symlink to a file outside the root
    /// and then writes a regular file (or hard link) at `a/1/x`.
    fn archive_over_own_symlink(outside: &std::path::Path, hard_link: bool) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(tar::EntryType::Symlink);
        link.set_size(0);
        link.set_cksum();
        builder.append_link(&mut link, "a/1/x", outside).unwrap();
        if hard_link {
            let mut hard = tar::Header::new_gnu();
            hard.set_entry_type(tar::EntryType::Link);
            hard.set_size(0);
            hard.set_cksum();
            builder.append_link(&mut hard, "a/1/y", "a/1/x").unwrap();
        } else {
            let mut header = tar::Header::new_gnu();
            header.set_size(3);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, "a/1/x", &b"bad"[..])
                .unwrap();
        }
        builder.into_inner().unwrap()
    }

    #[test]
    fn a_queued_file_over_an_archive_symlink_cannot_open_a_path_through_it() {
        // Writer threads running (past INLINE_BYTES), the queue full, then a
        // symlink to an outside directory, a small file at the same path
        // (only queued), and a large file below that path.
        let outside = tempfile::tempdir().unwrap();
        let mut builder = tar::Builder::new(Vec::new());
        let filler = vec![b'.'; 1 << 20];
        for i in 0..(super::INLINE_BYTES as usize / filler.len() + 1 + super::QUEUED_FILES) {
            let mut header = tar::Header::new_gnu();
            header.set_size(filler.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            builder
                .append_data(&mut header, format!("a/1/fill{i}"), &filler[..])
                .unwrap();
        }
        let mut link = tar::Header::new_gnu();
        link.set_entry_type(tar::EntryType::Symlink);
        link.set_size(0);
        link.set_cksum();
        builder
            .append_link(&mut link, "a/1/x", outside.path())
            .unwrap();
        let mut small = tar::Header::new_gnu();
        small.set_size(3);
        small.set_mode(0o644);
        small.set_cksum();
        builder
            .append_data(&mut small, "a/1/x", &b"bad"[..])
            .unwrap();
        let large = vec![b'!'; (1 << 20) + 1];
        let mut header = tar::Header::new_gnu();
        header.set_size(large.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder
            .append_data(&mut header, "a/1/x/escaped", &large[..])
            .unwrap();
        let data = builder.into_inner().unwrap();
        let root = tempfile::tempdir().unwrap();
        assert!(super::untar(&data[..], root.path(), &[], false).is_err());
        assert!(!outside.path().join("escaped").exists());
    }

    #[test]
    fn a_file_or_hard_link_over_the_archives_own_symlink_is_refused() {
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("victim");
        std::fs::write(&victim, b"keep").unwrap();
        for hard_link in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let error = super::untar(
                &archive_over_own_symlink(&victim, hard_link)[..],
                root.path(),
                &[],
                false,
            )
            .unwrap_err()
            .to_string();
            assert!(error.contains("own symlink"), "{error}");
            assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
        }
    }
}
