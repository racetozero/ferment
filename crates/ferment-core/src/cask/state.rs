//! Installed cask state in the Caskroom, in brew's layout:
//!
//! ```text
//! Caskroom/<token>/<version>/                      staged files
//! Caskroom/<token>/.metadata/INSTALL_RECEIPT.json
//! Caskroom/<token>/.metadata/config.json
//! Caskroom/<token>/.metadata/LATEST_DOWNLOAD_SHA256  (version :latest)
//! Caskroom/<token>/.metadata/<version>/<UTC timestamp>/Casks/<token>.json
//! ```

use super::CaskConfig;
use super::record::Artifact;
use crate::config::Paths;
use anyhow::{Context as _, Result};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

const CASKFILE_EXTENSIONS: [&str; 3] = ["json", "internal.json", "rb"];

pub fn metadata_dir(paths: &Paths, token: &str) -> PathBuf {
    paths.caskroom.join(token).join(".metadata")
}

fn names(dir: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .collect()
}

/// The installed version: the version whose newest timestamp directory
/// (across all versions) holds a caskfile, like brew's `Caskroom` lookup.
pub fn installed_version(paths: &Paths, token: &str) -> Option<String> {
    let metadata = metadata_dir(paths, token);
    let mut best: Option<(String, String)> = None;
    for version in names(&metadata) {
        if version.starts_with('.')
            || version.ends_with(".upgrading")
            || !metadata.join(&version).is_dir()
        {
            continue;
        }
        for stamp in names(&metadata.join(&version)) {
            let casks = metadata.join(&version).join(&stamp).join("Casks");
            if !CASKFILE_EXTENSIONS
                .iter()
                .any(|ext| casks.join(format!("{token}.{ext}")).is_file())
            {
                continue;
            }
            if best.as_ref().is_none_or(|(current, _)| stamp > *current) {
                best = Some((stamp, version.clone()));
            }
        }
    }
    best.map(|(_, version)| version)
}

/// Installed casks: Caskroom entries with an installed caskfile.
pub fn installed_casks(paths: &Paths) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = names(&paths.caskroom)
        .into_iter()
        .filter(|token| !token.starts_with('.'))
        .filter_map(|token| installed_version(paths, &token).map(|version| (token, version)))
        .collect();
    out.sort();
    out
}

/// `user/repo/token` of an installed cask from a third-party tap, read from
/// its install receipt; `None` for homebrew/cask casks and unknown tokens.
pub fn installed_tap_full_name(paths: &Paths, token: &str) -> Option<String> {
    let receipt = read_receipt(paths, token)?;
    let tap = receipt.pointer("/source/tap")?.as_str()?;
    (tap != "homebrew/cask" && tap.contains('/')).then(|| format!("{tap}/{token}"))
}

/// The third-party tap an installed cask's receipt names. Casks from
/// homebrew/cask and Homebrew's own former cask taps have none.
pub fn third_party_tap(paths: &Paths, token: &str) -> Option<String> {
    let receipt = read_receipt(paths, token)?;
    let tap = crate::tap::TapName::parse(receipt.pointer("/source/tap")?.as_str()?)?.full();
    (!tap.starts_with("homebrew/")).then_some(tap)
}

/// brew's metadata timestamp: UTC `%Y%m%d%H%M%S.%L`.
pub fn timestamp() -> String {
    let now = jiff::Timestamp::now();
    let millis = now.subsec_millisecond();
    format!("{}.{millis:03}", now.strftime("%Y%m%d%H%M%S"))
}

/// Write the installed caskfile `Casks/<token>.json` in a new timestamp
/// directory and remove older timestamp directories of that version.
pub fn write_caskfile(
    paths: &Paths,
    token: &str,
    version: &str,
    contents: &Value,
) -> Result<PathBuf> {
    super::guard(&paths.caskroom)?;
    let version_dir = metadata_dir(paths, token).join(version);
    let stamp = timestamp();
    let casks = version_dir.join(&stamp).join("Casks");
    std::fs::create_dir_all(&casks).with_context(|| {
        format!(
            "create {}. Check that you own {}",
            casks.display(),
            paths.caskroom.display()
        )
    })?;
    let file = casks.join(format!("{token}.json"));
    std::fs::write(&file, serde_json::to_string(contents)?)
        .with_context(|| format!("write {}", file.display()))?;
    for old in names(&version_dir) {
        if old != stamp {
            let _ = std::fs::remove_dir_all(version_dir.join(old));
        }
    }
    Ok(file)
}

pub fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

pub fn write_json(path: &Path, value: &Value, pretty: bool) -> Result<()> {
    super::guard(path)?;
    let text = if pretty {
        serde_json::to_string_pretty(value)?
    } else {
        serde_json::to_string(value)?
    };
    crate::store::write_atomic(path, text.as_bytes())
}

pub fn read_config(paths: &Paths, token: &str) -> Option<CaskConfig> {
    read_json(&metadata_dir(paths, token).join("config.json"))
        .map(|value| CaskConfig::from_json(&value))
}

pub fn write_config(paths: &Paths, token: &str, config: &CaskConfig) -> Result<()> {
    write_json(
        &metadata_dir(paths, token).join("config.json"),
        &config.to_json(),
        false,
    )
}

pub fn read_receipt(paths: &Paths, token: &str) -> Option<Value> {
    read_json(&metadata_dir(paths, token).join("INSTALL_RECEIPT.json"))
}

/// The receipt's `uninstall_artifacts`, decoded.
pub fn receipt_artifacts(receipt: &Value) -> Option<Vec<Artifact>> {
    let list = receipt.get("uninstall_artifacts")?.as_array()?;
    let mut artifacts: Vec<Artifact> = list.iter().filter_map(Artifact::from_receipt).collect();
    artifacts.sort_by_key(Artifact::rank);
    Some(artifacts)
}

pub(super) fn uninstall_artifacts(artifacts: &[Artifact]) -> Vec<Value> {
    artifacts
        .iter()
        .filter(|artifact| artifact.has_uninstall_phase())
        .map(Artifact::to_receipt)
        .collect()
}

/// Everything recorded in `INSTALL_RECEIPT.json`.
pub struct ReceiptInput<'a> {
    pub homebrew_version: &'a str,
    pub tap: &'a str,
    pub tap_git_head: Option<&'a str>,
    pub version: &'a str,
    pub source_path: &'a Path,
    pub arch: &'a str,
    pub macos_version: Option<(u32, u32)>,
    pub installed_on_request: bool,
    pub artifacts: &'a [Artifact],
    /// `(token, version)` of cask dependencies, and formula dependency names.
    pub cask_dependencies: &'a [(String, String)],
    pub formula_dependencies: &'a [(String, String)],
    /// What a single-app `auto_updates` cask's app reported at install
    /// (`source.bundle_short_version`, `source.bundle_version`).
    pub app_versions: crate::outdated::AppVersions,
}

/// Build the receipt with brew's key order (`Cask::Tab#to_json`).
pub fn build_receipt(input: &ReceiptInput<'_>) -> Value {
    let time = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs());
    let mut dependencies = Map::new();
    let entries = |list: &[(String, String)]| -> Value {
        list.iter().map(|(name, version)| json!({"full_name": name, "version": version, "declared_directly": true})).collect()
    };
    if !input.cask_dependencies.is_empty() {
        dependencies.insert("cask".into(), entries(input.cask_dependencies));
    }
    if !input.formula_dependencies.is_empty() {
        dependencies.insert("formula".into(), entries(input.formula_dependencies));
    }
    let os_version = input
        .macos_version
        .map(|(major, minor)| format!("macOS {major}.{minor}"));
    let mut source = json!({
        "tap": input.tap,
        "tap_git_head": input.tap_git_head,
        "version": input.version,
        "path": input.source_path.to_string_lossy(),
    });
    for (key, value) in [
        ("bundle_short_version", &input.app_versions.0),
        ("bundle_version", &input.app_versions.1),
    ] {
        if let Some(value) = value {
            source[key] = json!(value);
        }
    }
    json!({
        "homebrew_version": input.homebrew_version,
        "loaded_from_api": true,
        "loaded_from_internal_api": true,
        "uninstall_flight_blocks": false,
        "installed_on_request": input.installed_on_request,
        "time": time,
        "runtime_dependencies": dependencies,
        "source": source,
        "arch": input.arch,
        "uninstall_artifacts": uninstall_artifacts(input.artifacts),
        "built_on": {
            "os": "Macintosh",
            "os_version": os_version,
            "cpu_family": null,
            "xcode": null,
            "clt": null,
            "preferred_perl": null,
        },
    })
}

/// The pin link `var/homebrew/pinned_casks/<token>`, when present.
pub fn is_pinned(paths: &Paths, token: &str) -> bool {
    pin_path(paths, token).symlink_metadata().is_ok()
}

pub(super) fn pin_path(paths: &Paths, token: &str) -> PathBuf {
    paths.prefix.join("var/homebrew/pinned_casks").join(token)
}

/// Remove one version's staged files and metadata (brew's
/// `purge_versioned_files`), then the receipt, config and empty
/// directories.
pub fn purge_version(paths: &Paths, token: &str, version: &str) -> Result<()> {
    super::guard(&paths.caskroom)?;
    let staged = paths.caskroom.join(token).join(version);
    if staged.symlink_metadata().is_ok() {
        crate::install::make_writable_and_remove(&staged).with_context(|| {
            format!(
                "remove {}. Remove it yourself with `rm -rf {}`",
                staged.display(),
                staged.display()
            )
        })?;
    }
    let metadata = metadata_dir(paths, token);
    let _ = std::fs::remove_dir_all(metadata.join(version));
    for file in [
        "INSTALL_RECEIPT.json",
        "LATEST_DOWNLOAD_SHA256",
        "config.json",
    ] {
        let _ = std::fs::remove_file(metadata.join(file));
    }
    let _ = std::fs::remove_dir(&metadata);
    let _ = std::fs::remove_dir(paths.caskroom.join(token));
    Ok(())
}

/// Remove `Caskroom/<token>` entirely (zap, `uninstall --force`).
pub fn purge_all(paths: &Paths, token: &str) -> Result<()> {
    super::guard(&paths.caskroom)?;
    let rack = paths.caskroom.join(token);
    if rack.symlink_metadata().is_ok() {
        crate::install::make_writable_and_remove(&rack).with_context(|| {
            format!(
                "remove {}. Remove it yourself with `rm -rf {}`",
                rack.display(),
                rack.display()
            )
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(root: &Path) -> Paths {
        let platform = crate::config::Platform::detect();
        Paths::resolve(&platform, |name| match name {
            "FERMENT_PREFIX" => Some(root.join("prefix")),
            "HOMEBREW_CACHE" => Some(root.join("cache")),
            "HOME" => Some(root.join("home")),
            _ => None,
        })
    }

    #[test]
    fn installed_version_follows_the_newest_timestamp() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths(dir.path());
        assert_eq!(installed_version(&paths, "x"), None);
        let file = write_caskfile(&paths, "x", "1.0", &json!({})).unwrap();
        assert!(file.ends_with("Casks/x.json"));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{}");
        assert_eq!(installed_version(&paths, "x").as_deref(), Some("1.0"));
        // A newer timestamp under another version wins.
        let newer = metadata_dir(&paths, "x")
            .join("2.0")
            .join("29991231235959.999")
            .join("Casks");
        std::fs::create_dir_all(&newer).unwrap();
        std::fs::write(newer.join("x.json"), "{}").unwrap();
        assert_eq!(installed_version(&paths, "x").as_deref(), Some("2.0"));
        // Rewriting a version keeps one timestamp directory.
        write_caskfile(&paths, "x", "1.0", &json!({})).unwrap();
        assert_eq!(names(&metadata_dir(&paths, "x").join("1.0")).len(), 1);
        assert_eq!(
            installed_casks(&paths),
            [("x".to_owned(), "2.0".to_owned())]
        );
        std::fs::create_dir_all(paths.caskroom.join("x/2.0")).unwrap();
        purge_version(&paths, "x", "2.0").unwrap();
        assert_eq!(installed_version(&paths, "x").as_deref(), Some("1.0"));
        purge_all(&paths, "x").unwrap();
        assert!(!paths.caskroom.join("x").exists());
    }

    #[test]
    fn timestamp_has_brew_shape() {
        let stamp = timestamp();
        assert_eq!(stamp.len(), 18);
        assert_eq!(&stamp[14..15], ".");
    }

    #[test]
    fn receipt_has_brew_key_order() {
        let placeholders = super::super::record::Placeholders {
            appdir: "/A".into(),
            prefix: "/P".into(),
            cellar: "/P/Cellar".into(),
            home: "/H".into(),
        };
        let artifacts: Vec<Artifact> = [
            json!([":binary", ["op"]]),
            json!([":pkg", ["x.pkg"]]),
            json!([":zap", {":trash": "~/.config/op"}]),
        ]
        .iter()
        .filter_map(|tuple| Artifact::from_api(tuple, &placeholders))
        .collect();
        let receipt = build_receipt(&ReceiptInput {
            homebrew_version: "7.0.21",
            tap: "homebrew/cask",
            tap_git_head: Some("abc"),
            version: "2.43.0",
            source_path: Path::new("/c/api/internal/packages.arm64_golden_gate.jws.json"),
            arch: "arm64",
            macos_version: Some((27, 0)),
            installed_on_request: true,
            artifacts: &artifacts,
            cask_dependencies: &[],
            formula_dependencies: &[],
            app_versions: (Some("2.43.0".into()), None),
        });
        let keys: Vec<&String> = receipt.as_object().unwrap().keys().collect();
        assert_eq!(
            keys,
            [
                "homebrew_version",
                "loaded_from_api",
                "loaded_from_internal_api",
                "uninstall_flight_blocks",
                "installed_on_request",
                "time",
                "runtime_dependencies",
                "source",
                "arch",
                "uninstall_artifacts",
                "built_on"
            ]
        );
        assert_eq!(
            receipt["uninstall_artifacts"],
            json!([{"binary": ["op"]}, {"zap": [{"trash": "~/.config/op"}]}])
        );
        assert_eq!(receipt["runtime_dependencies"], json!({}));
        // An app version that was not reported is left out, as brew's `compact`.
        assert_eq!(receipt["source"]["bundle_short_version"], "2.43.0");
        assert!(receipt["source"].get("bundle_version").is_none());
        assert_eq!(receipt_artifacts(&receipt).unwrap().len(), 2);
    }
}
