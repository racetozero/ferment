//! Installed state, read straight from the Cellar and the prefix's link
//! directories. There is no database: `brew` reads and writes the same files.

use crate::config::Paths;
use crate::version::compare_pkg_versions;
use anyhow::{Context as _, Result};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::os::unix::ffi::OsStrExt as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

/// One installed version directory, `Cellar/<name>/<version>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keg {
    pub name: String,
    pub version: String,
    pub path: PathBuf,
}

impl Keg {
    pub fn new(paths: &Paths, name: &str, version: &str) -> Keg {
        Keg {
            name: name.to_owned(),
            version: version.to_owned(),
            path: paths.cellar.join(name).join(version),
        }
    }

    pub fn receipt_path(&self) -> PathBuf {
        self.path.join("INSTALL_RECEIPT.json")
    }

    pub fn receipt(&self) -> Option<Receipt> {
        Receipt::read(&self.receipt_path())
    }
}

/// The threads that read directories and receipts. Opening a file takes a
/// kernel-wide lock on macOS: more than four threads save almost no time and
/// use much more of the processor.
static SCANNERS: LazyLock<rayon::ThreadPool> = LazyLock::new(|| {
    rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        // As much as the main thread has: a scan may evaluate a formula.
        .stack_size(8 << 20)
        .build()
        .expect("start 4 threads to read the Cellar; raise the process limit (`ulimit -u`)")
});

/// `f` of every item, in order, for an `f` that mostly waits for the file
/// system.
pub fn scan<T: Sync, R: Send>(items: &[T], f: impl Fn(&T) -> R + Send + Sync) -> Vec<R> {
    SCANNERS.install(|| items.par_iter().with_max_len(4).map(&f).collect())
}

fn dir_names(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .collect()
}

/// Every directory in the Cellar, sorted, also those that hold no keg.
pub fn rack_names(paths: &Paths) -> Vec<String> {
    let mut names = dir_names(&paths.cellar);
    names.sort_unstable();
    names
}

/// Names of every rack in the Cellar, sorted.
pub fn installed_formulae(paths: &Paths) -> Vec<String> {
    let mut names = rack_names(paths);
    // A rack with no keg is not installed (brew ignores empty racks).
    let mut has_keg = scan(&names, |name| {
        std::fs::read_dir(paths.cellar.join(name)).is_ok_and(|mut entries| {
            entries.any(|entry| entry.is_ok_and(|e| !e.file_name().as_bytes().starts_with(b".")))
        })
    })
    .into_iter();
    names.retain(|_| has_keg.next() == Some(true));
    names
}

/// Refuse a formula or cask name that is not one directory name, such as
/// `..` or `.`: `Cellar/..` is the prefix, and removing it deletes everything.
pub fn check_package_name(name: &str) -> anyhow::Result<()> {
    if name.is_empty() || name.starts_with('.') || name.contains(['/', '\0']) {
        anyhow::bail!(
            "`{name}` is not a formula or cask name. Names are one word such as `wget` or `firefox`, or `user/repo/name` for a tap; check the spelling"
        );
    }
    Ok(())
}

/// Installed kegs of one formula, oldest first.
pub fn kegs(paths: &Paths, name: &str) -> Vec<Keg> {
    let mut versions = dir_names(&paths.cellar.join(name));
    versions.sort_by(|a, b| compare_pkg_versions(a, b));
    versions
        .into_iter()
        .map(|version| Keg::new(paths, name, &version))
        .collect()
}

/// Resolve a symlink inside the prefix to the keg version it names, when it
/// points into `Cellar/<name>/<version>`.
fn link_version(link: &Path, name: &str) -> Option<String> {
    let target = std::fs::read_link(link).ok()?;
    let version = target.file_name()?.to_str()?.to_owned();
    let rack = target.parent()?.file_name()?.to_str()?;
    (rack == name).then_some(version)
}

/// The version `opt/<name>` points to.
pub fn opt_version(paths: &Paths, name: &str) -> Option<String> {
    link_version(&paths.opt().join(name), name)
}

/// The version `var/homebrew/linked/<name>` points to.
pub fn linked_version(paths: &Paths, name: &str) -> Option<String> {
    link_version(&paths.linked().join(name), name)
}

/// The version `var/homebrew/pinned/<name>` points to.
pub fn pinned_version(paths: &Paths, name: &str) -> Option<String> {
    link_version(&paths.pinned().join(name), name)
}

/// brew's `resolve_default_keg`: the opt-linked keg, else the linked keg,
/// else the only keg, else the newest.
pub fn current_keg(paths: &Paths, name: &str) -> Option<Keg> {
    let kegs = kegs(paths, name);
    for version in [opt_version(paths, name), linked_version(paths, name)]
        .into_iter()
        .flatten()
    {
        if let Some(keg) = kegs.iter().find(|keg| keg.version == version) {
            return Some(keg.clone());
        }
    }
    kegs.into_iter().last()
}

/// A dependency entry in a receipt.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RuntimeDependency {
    pub full_name: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub revision: Option<u32>,
    #[serde(default)]
    pub bottle_rebuild: Option<u32>,
    #[serde(default)]
    pub pkg_version: Option<String>,
    #[serde(default)]
    pub declared_directly: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compatibility_version: Option<u32>,
}

/// `INSTALL_RECEIPT.json`. Fields ferment does not model are kept in `extra`
/// and written back unchanged.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Receipt {
    #[serde(default)]
    pub homebrew_version: Option<String>,
    #[serde(default)]
    pub installed_on_request: Option<bool>,
    #[serde(default)]
    pub installed_as_dependency: Option<bool>,
    #[serde(default)]
    pub poured_from_bottle: Option<bool>,
    #[serde(default)]
    pub built_as_bottle: Option<bool>,
    #[serde(default)]
    pub time: Option<i64>,
    #[serde(default)]
    pub runtime_dependencies: Option<Vec<RuntimeDependency>>,
    #[serde(default)]
    pub source: Option<Value>,
    #[serde(default)]
    pub arch: Option<String>,
    #[serde(default)]
    pub aliases: Option<Vec<String>>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Receipt {
    pub fn read(path: &Path) -> Option<Receipt> {
        let bytes = std::fs::read(path).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    pub fn on_request(&self) -> bool {
        self.installed_on_request
            .unwrap_or_else(|| !self.installed_as_dependency.unwrap_or(false))
    }

    /// The rack names of the recorded runtime dependencies. A tap dependency
    /// is recorded as `user/repo/name` but installed as `Cellar/name`.
    pub fn runtime_dependency_racks(&self) -> Option<Vec<String>> {
        let deps = self.runtime_dependencies.as_ref()?;
        Some(
            deps.iter()
                .map(|dep| {
                    let full = dep.full_name.as_str();
                    full.rsplit('/').next().unwrap_or(full).to_owned()
                })
                .collect(),
        )
    }

    /// The tap recorded in `source.tap`, such as `homebrew/core`.
    pub fn tap(&self) -> Option<&str> {
        self.source.as_ref()?.get("tap")?.as_str()
    }

    pub fn version_scheme(&self) -> u32 {
        self.source
            .as_ref()
            .and_then(|source| source.get("versions"))
            .and_then(|versions| versions.get("version_scheme"))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32
    }

    /// Set `installed_on_request` in place, keeping every other byte of
    /// brew's formatting intact where possible.
    pub fn set_on_request(path: &Path, value: bool) -> Result<()> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("read the install receipt {}", path.display()))?;
        let mut json: Map<String, Value> = serde_json::from_str(&text)
            .with_context(|| format!("parse the install receipt {}", path.display()))?;
        json.insert("installed_on_request".to_owned(), Value::Bool(value));
        let rendered = serde_json::to_string_pretty(&json)?;
        crate::store::write_atomic(path, rendered.as_bytes())
    }
}

/// Installed casks: `Caskroom/<token>/<version>` directories.
pub fn installed_casks(paths: &Paths) -> Vec<String> {
    let mut tokens = dir_names(&paths.caskroom);
    tokens.retain(|token| !dir_names(&paths.caskroom.join(token)).is_empty());
    tokens.sort_unstable();
    tokens
}

/// Installed versions of one cask, oldest first by directory time.
pub fn cask_versions(paths: &Paths, token: &str) -> Vec<String> {
    let rack = paths.caskroom.join(token);
    let mut versions: Vec<(std::time::SystemTime, String)> = dir_names(&rack)
        .into_iter()
        .map(|version| {
            let modified = std::fs::metadata(rack.join(&version))
                .and_then(|meta| meta.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            (modified, version)
        })
        .collect();
    versions.sort();
    versions.into_iter().map(|(_, version)| version).collect()
}

/// What a directory tree holds. Files with several names are kept apart,
/// because only the whole tree shows which names are the same file.
#[derive(Default)]
struct Tree {
    /// Names of files, except `.DS_Store`.
    files: u64,
    /// Bytes of everything that is not in `linked`.
    bytes: u64,
    /// `((device, inode), bytes)` of every counted name of a hard-linked file.
    linked: Vec<((u64, u64), u64)>,
}

impl Tree {
    fn read(dir: &Path, directory_links: bool) -> Tree {
        let mut tree = Tree::default();
        let Ok(entries) = std::fs::read_dir(dir) else {
            return tree;
        };
        let mut dirs = Vec::new();
        for entry in entries.flatten() {
            let Ok(meta) = entry.metadata() else { continue };
            let is_file = if meta.is_dir() {
                dirs.push(entry.path());
                false
            } else {
                entry.file_name() != ".DS_Store"
                    && !(directory_links && meta.is_symlink() && entry.path().is_dir())
            };
            tree.files += u64::from(is_file);
            if is_file && meta.nlink() > 1 {
                tree.linked.push(((meta.dev(), meta.ino()), meta.len()));
            } else {
                tree.bytes += meta.len();
            }
        }
        dirs.par_iter()
            .map(|dir| Tree::read(dir, directory_links))
            .reduce(Tree::default, Tree::join)
            .join(tree)
    }

    fn join(mut self, mut other: Tree) -> Tree {
        self.files += other.files;
        self.bytes += other.bytes;
        self.linked.append(&mut other.linked);
        self
    }
}

/// `(file names, bytes, extra names)` of the tree below `dir`, which is not
/// followed out of by symlinks. Bytes count each file once; extra names are
/// the hard links beyond the first of each file. With `directory_links`, a
/// symlink to a directory is a directory and not a file.
pub(crate) fn tree_usage(dir: &Path, directory_links: bool) -> (u64, u64, u64) {
    let mut tree = SCANNERS.install(|| Tree::read(dir, directory_links));
    let names = tree.linked.len();
    tree.linked.sort_unstable();
    tree.linked.dedup_by_key(|(inode, _)| *inode);
    let bytes = tree.linked.iter().map(|(_, bytes)| bytes).sum::<u64>() + tree.bytes;
    (tree.files, bytes, (names - tree.linked.len()) as u64)
}

/// Count files (not directories, not `.DS_Store`) and total bytes, like
/// brew's `abv`. Hard links are counted once.
pub fn disk_usage(path: &Path) -> (u64, u64) {
    let (names, bytes, extra) = tree_usage(path, false);
    (names - extra, bytes)
}

/// brew's `abv` text: `92 files, 4.5MB` (base-1000 units).
pub fn abv(path: &Path) -> String {
    let (files, bytes) = disk_usage(path);
    let size = disk_size(bytes);
    if files > 1 {
        format!("{} files, {size}", thousands(files))
    } else {
        size
    }
}

pub fn disk_size(bytes: u64) -> String {
    let (value, unit) = if bytes >= 1_000_000_000 {
        (bytes as f64 / 1e9, "GB")
    } else if bytes >= 1_000_000 {
        (bytes as f64 / 1e6, "MB")
    } else if bytes >= 1_000 {
        (bytes as f64 / 1e3, "KB")
    } else {
        return format!("{bytes}B");
    };
    let text = format!("{value:.1}");
    format!("{}{unit}", text.strip_suffix(".0").unwrap_or(&text))
}

fn thousands(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, ch) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_use_base_1000_like_brew() {
        assert_eq!(disk_size(4_500_000), "4.5MB");
        assert_eq!(disk_size(2_000), "2KB");
        assert_eq!(disk_size(999), "999B");
        assert_eq!(thousands(1234567), "1,234,567");
    }

    #[test]
    fn kegs_and_links_resolve_from_the_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let platform = crate::config::Platform::detect();
        let mut paths = Paths::from_env(&platform);
        paths.prefix = dir.path().to_path_buf();
        paths.cellar = dir.path().join("Cellar");
        for version in ["1.10", "1.9_1"] {
            std::fs::create_dir_all(paths.cellar.join("foo").join(version)).unwrap();
        }
        std::fs::create_dir_all(paths.opt()).unwrap();
        std::os::unix::fs::symlink("../Cellar/foo/1.9_1", paths.opt().join("foo")).unwrap();
        let versions: Vec<_> = kegs(&paths, "foo")
            .into_iter()
            .map(|keg| keg.version)
            .collect();
        assert_eq!(versions, ["1.9_1", "1.10"]);
        assert_eq!(opt_version(&paths, "foo").as_deref(), Some("1.9_1"));
        assert_eq!(current_keg(&paths, "foo").unwrap().version, "1.9_1");
        assert_eq!(installed_formulae(&paths), ["foo"]);
    }
}
