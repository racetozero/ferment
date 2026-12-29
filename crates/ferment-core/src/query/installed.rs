//! Installed formulae and casks, read from the Cellar, the Caskroom and the
//! link directories the way brew reads them.

use crate::cellar::{self, Keg, Receipt};
use crate::config::Paths;
use std::path::PathBuf;
use std::sync::OnceLock;

/// One installed formula: `Cellar/<name>` with at least one keg.
pub struct Rack {
    pub name: String,
    /// Kegs sorted by version, oldest first.
    pub kegs: Vec<Keg>,
    pub opt: Option<String>,
    pub linked: Option<String>,
    pub pinned: Option<String>,
    receipt: OnceLock<Option<Receipt>>,
}

impl Rack {
    pub fn read(paths: &Paths, name: &str) -> Option<Rack> {
        let kegs = cellar::kegs(paths, name);
        if kegs.is_empty() {
            return None;
        }
        Some(Rack {
            name: name.to_owned(),
            kegs,
            opt: cellar::opt_version(paths, name),
            linked: cellar::linked_version(paths, name),
            pinned: cellar::pinned_version(paths, name),
            receipt: OnceLock::new(),
        })
    }

    /// brew's `any_installed_keg`: the opt-linked keg, else the linked keg,
    /// else the newest keg.
    pub fn current(&self) -> &Keg {
        for version in [self.opt.as_deref(), self.linked.as_deref()]
            .into_iter()
            .flatten()
        {
            if let Some(keg) = self.kegs.iter().find(|keg| keg.version == version) {
                return keg;
            }
        }
        self.kegs.last().expect("a rack has at least one keg")
    }

    /// The receipt of the current keg.
    pub fn receipt(&self) -> Option<&Receipt> {
        self.receipt
            .get_or_init(|| self.current().receipt())
            .as_ref()
    }

    /// The tap recorded in the receipt, when it is not homebrew/core.
    pub fn tap(&self) -> Option<&str> {
        self.receipt()
            .and_then(Receipt::tap)
            .filter(|tap| *tap != "homebrew/core")
    }

    /// `user/repo/name` for tap formulae, the bare name for core formulae.
    pub fn full_name(&self) -> String {
        match self.tap() {
            Some(tap) => format!("{tap}/{}", self.name),
            None => self.name.clone(),
        }
    }

    /// Full names of the runtime dependencies recorded in the receipt, in
    /// receipt order. `None` when the receipt has no such list.
    pub fn runtime_dependency_names(&self) -> Option<Vec<&str>> {
        let deps = self.receipt()?.runtime_dependencies.as_ref()?;
        Some(
            deps.iter()
                .map(|dep| dep.full_name.as_str())
                .filter(|name| !name.is_empty())
                .collect(),
        )
    }

    pub fn on_request(&self) -> bool {
        self.receipt()
            .is_some_and(|receipt| receipt.installed_on_request == Some(true))
    }

    /// Whether any keg was built here instead of poured from a bottle.
    pub fn built_from_source(&self) -> bool {
        self.kegs.iter().any(|keg| {
            keg.receipt()
                .is_some_and(|receipt| receipt.poured_from_bottle != Some(true))
        })
    }

    pub fn is_linked(&self, keg: &Keg) -> bool {
        self.linked.as_deref() == Some(keg.version.as_str())
    }
}

/// The rack of a homebrew/core formula: `None` when the rack is missing or
/// was installed from another tap under the same name (brew's
/// `installed_kegs(from_tap: true)` then sees no kegs for the core formula).
pub fn core_rack(paths: &Paths, name: &str) -> Option<Rack> {
    Rack::read(paths, name).filter(|rack| rack.tap().is_none())
}

/// Every installed formula, sorted by rack name.
pub fn racks(paths: &Paths) -> Vec<Rack> {
    cellar::scan(&cellar::rack_names(paths), |name| {
        let rack = Rack::read(paths, name)?;
        // Nearly every caller asks for the receipt: read it on this thread.
        rack.receipt();
        Some(rack)
    })
    .into_iter()
    .flatten()
    .collect()
}

/// The last component of `user/repo/name`.
pub fn short_name(full_name: &str) -> &str {
    full_name.rsplit('/').next().unwrap_or(full_name)
}

/// One installed cask: `Caskroom/<token>` with an installed caskfile.
pub struct InstalledCask {
    pub token: String,
    /// The version directory of the newest installed caskfile.
    pub version: String,
    /// `.metadata/<version>/<timestamp>` of that caskfile.
    pub metadata_dir: PathBuf,
    pub pinned: Option<String>,
}

impl InstalledCask {
    /// brew's lookup: the newest `.metadata/<version>/<timestamp>` directory
    /// that holds `Casks/<token>.{json,internal.json,rb}`.
    pub fn read(paths: &Paths, token: &str) -> Option<InstalledCask> {
        let metadata = paths.caskroom.join(token).join(".metadata");
        let mut best: Option<(String, String, PathBuf)> = None;
        for version in std::fs::read_dir(&metadata).ok()?.flatten() {
            if !version.file_type().is_ok_and(|kind| kind.is_dir()) {
                continue;
            }
            let Ok(stamps) = std::fs::read_dir(version.path()) else {
                continue;
            };
            for stamp in stamps.flatten() {
                let stamp_name = stamp.file_name().to_string_lossy().into_owned();
                let casks = stamp.path().join("Casks");
                let has_caskfile = ["json", "internal.json", "rb"]
                    .iter()
                    .any(|ext| casks.join(format!("{token}.{ext}")).is_file());
                if has_caskfile
                    && best
                        .as_ref()
                        .is_none_or(|(current, _, _)| stamp_name > *current)
                {
                    let version_name = version.file_name().to_string_lossy().into_owned();
                    best = Some((stamp_name, version_name, stamp.path()));
                }
            }
        }
        let (_, version, metadata_dir) = best?;
        let pinned = std::fs::read_link(paths.prefix.join("var/homebrew/pinned_casks").join(token))
            .ok()
            .and_then(|target| {
                target
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            });
        Some(InstalledCask {
            token: token.to_owned(),
            version,
            metadata_dir,
            pinned,
        })
    }

    /// The cask install receipt as JSON.
    pub fn receipt(&self, paths: &Paths) -> Option<serde_json::Value> {
        let path = paths
            .caskroom
            .join(&self.token)
            .join(".metadata/INSTALL_RECEIPT.json");
        serde_json::from_slice(&std::fs::read(path).ok()?).ok()
    }

    /// The install time brew reports: the timestamp directory name
    /// (`%Y%m%d%H%M%S.%L`, UTC) as Unix seconds.
    pub fn install_time(&self) -> Option<i64> {
        let name = self.metadata_dir.file_name()?.to_str()?;
        let digits = name.split('.').next()?;
        if digits.len() != 14 {
            return None;
        }
        let civil = jiff::civil::DateTime::strptime("%Y%m%d%H%M%S", digits).ok()?;
        // brew wrote the name in local time.
        Some(
            super::term::LOCAL_ZONE
                .to_ambiguous_timestamp(civil)
                .compatible()
                .ok()?
                .as_second(),
        )
    }

    pub fn staged_path(&self, paths: &Paths) -> PathBuf {
        paths.caskroom.join(&self.token).join(&self.version)
    }
}

/// Every installed cask, sorted by token. Symlinked (renamed) entries
/// resolve to their target token once.
pub fn casks(paths: &Paths) -> Vec<InstalledCask> {
    let Ok(entries) = std::fs::read_dir(&paths.caskroom) else {
        return Vec::new();
    };
    let mut tokens: Vec<String> = entries
        .flatten()
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| {
            let path = entry.path();
            let real = if entry.file_type().is_ok_and(|kind| kind.is_symlink()) {
                std::fs::canonicalize(&path).ok()?
            } else {
                path
            };
            real.file_name()?.to_str().map(str::to_owned)
        })
        .filter(|token| !token.starts_with('.'))
        .collect();
    tokens.sort_unstable();
    tokens.dedup();
    tokens
        .iter()
        .filter_map(|token| InstalledCask::read(paths, token))
        .collect()
}

/// Whether `Cellar/<name>` is a directory (brew's `Formula.rack_installed?`
/// also requires a keg inside it).
pub fn rack_installed(paths: &Paths, name: &str) -> bool {
    let rack = paths.cellar.join(short_name(name));
    std::fs::read_dir(&rack)
        .is_ok_and(|mut entries| entries.any(|entry| entry.is_ok_and(|e| e.path().is_dir())))
}

/// brew's `compute_disk_usage`: walks with `lstat` (symlinks are not
/// followed), counts every file name (hard links included) but adds each
/// inode's size once, and counts a symlink to a directory as a directory.
/// Returns `(files, bytes)`.
pub fn disk_usage(path: &std::path::Path) -> (u64, u64) {
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return (0, 0);
    };
    let root = if meta.file_type().is_symlink() {
        match std::fs::canonicalize(path) {
            Ok(real) => real,
            Err(_) => return (1, 0),
        }
    } else {
        path.to_path_buf()
    };
    if !root.is_dir() {
        return (
            1,
            std::fs::symlink_metadata(&root).map_or(0, |meta| meta.len()),
        );
    }
    let own = std::fs::symlink_metadata(&root).map_or(0, |meta| meta.len());
    let (names, bytes, _) = cellar::tree_usage(&root, true);
    (names, own + bytes)
}

/// brew's `Pathname#abv`: `1,234 files, 5.6MB`, or just the size for one file.
pub fn abv(path: &std::path::Path) -> String {
    let (files, bytes) = disk_usage(path);
    let size = crate::cellar::disk_size(bytes);
    if files > 1 {
        let digits = files.to_string();
        let mut grouped = String::new();
        for (position, digit) in digits.chars().enumerate() {
            if position > 0 && (digits.len() - position) % 3 == 0 {
                grouped.push(',');
            }
            grouped.push(digit);
        }
        format!("{grouped} files, {size}")
    } else {
        size
    }
}
