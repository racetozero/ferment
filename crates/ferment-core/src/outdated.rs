//! Outdated formulae and casks, with brew's rules (`Formula#outdated_kegs`,
//! `Cask#outdated_version`).
//!
//! A formula is outdated when none of its installed kegs is current. A keg
//! is current when its version scheme and package version are not behind
//! the index's and it is opt-linked, linked, or the formula is pinned. A
//! HEAD keg keeps the formula current (checking HEAD needs a fetch). A
//! disabled formula is never outdated. A cask is outdated when its
//! installed version differs from the index's, except for `version :latest`
//! casks (candidates with `--greedy` or `--greedy-latest`), `auto_updates` casks
//! with one app (only when the app is older than the index's version, also
//! with `--greedy`), and other `auto_updates` casks (only with
//! `--greedy`/`--greedy-auto-updates`).

use crate::cask::record::Artifact;
use crate::cellar::Receipt;
use crate::index::{CaskId, FormulaId, Index, cask_flags, formula_flags};
use crate::query::installed::{InstalledCask, Rack};
use crate::version::{PkgVersion, Version};
use std::cmp::Ordering;
use std::path::{Path, PathBuf};

/// One outdated formula or cask, as `outdated --json=v2` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outdated {
    pub name: String,
    pub installed_versions: Vec<String>,
    pub current_version: String,
    pub pinned: bool,
    pub pinned_version: Option<String>,
}

/// The receipt's `source.versions.version_scheme` of a keg of `rack`.
fn keg_scheme(rack: &Rack, keg: &crate::cellar::Keg) -> u32 {
    if keg == rack.current() {
        rack.receipt().map_or(0, Receipt::version_scheme)
    } else {
        keg.receipt().map_or(0, |receipt| receipt.version_scheme())
    }
}

/// The outdated kegs of an installed formula, oldest first; empty when the
/// formula is current (brew's `outdated_kegs`).
pub fn outdated_kegs(index: &Index, rack: &Rack, id: FormulaId) -> Vec<String> {
    if index.formula_flags(id) & formula_flags::DISABLED != 0 {
        return Vec::new();
    }
    let latest_scheme = index.formula_version_scheme(id);
    let latest = PkgVersion::parse(&index.formula_pkg_version(id));
    let latest_text = index.formula_pkg_version(id);
    let mut kegs: Vec<(u32, &crate::cellar::Keg)> = rack
        .kegs
        .iter()
        .map(|keg| (keg_scheme(rack, keg), keg))
        .collect();
    for (scheme, keg) in &kegs {
        if Version::new(&keg.version).is_head() {
            return Vec::new();
        }
        let version = PkgVersion::parse(&keg.version);
        if latest_scheme > *scheme && latest_text != keg.version {
            continue;
        }
        if latest_scheme == *scheme && latest.compare(&version) == Ordering::Greater {
            continue;
        }
        let linked = rack.opt.as_deref() == Some(keg.version.as_str())
            || rack.linked.as_deref() == Some(keg.version.as_str());
        if !linked && rack.pinned.is_none() {
            continue;
        }
        return Vec::new();
    }
    kegs.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| PkgVersion::parse(&a.1.version).compare(&PkgVersion::parse(&b.1.version)))
    });
    kegs.into_iter()
        .map(|(_, keg)| keg.version.clone())
        .collect()
}

/// The outdated entry of an installed core formula, or `None` when current.
pub fn formula(index: &Index, rack: &Rack, id: FormulaId) -> Option<Outdated> {
    let kegs = outdated_kegs(index, rack, id);
    if kegs.is_empty() {
        return None;
    }
    Some(Outdated {
        name: rack.full_name(),
        installed_versions: kegs,
        current_version: index.formula_pkg_version(id),
        pinned: rack.pinned.is_some(),
        pinned_version: rack.pinned.clone(),
    })
}

/// Greedy options of `outdated`/`upgrade` for casks.
#[derive(Debug, Clone, Copy, Default)]
pub struct Greedy {
    pub all: bool,
    pub latest: bool,
    pub auto_updates: bool,
}

/// What an app bundle reports: `CFBundleShortVersionString` and
/// `CFBundleVersion`. The cask receipt records the same pair at install.
pub type AppVersions = (Option<String>, Option<String>);

/// The versions in an app bundle's `Info.plist`, or `None` when it cannot
/// be read.
pub fn bundle_versions(app: &Path) -> Option<AppVersions> {
    let present = |value: String| (!value.is_empty()).then_some(value);
    let (short, build) = if cfg!(target_os = "macos") {
        // plutil also reads binary property lists.
        let (short, build) = crate::cask::artifacts::bundle_versions(app)?;
        (present(short), present(build))
    } else {
        let text = std::fs::read_to_string(app.join("Contents/Info.plist")).ok()?;
        let value = |key: &str| {
            let at = text.find(&format!("<key>{key}</key>"))?;
            let rest = &text[at..];
            let start = rest.find("<string>")? + "<string>".len();
            let end = rest[start..].find("</string>")? + start;
            present(rest[start..end].trim().to_owned())
        };
        (
            value("CFBundleShortVersionString"),
            value("CFBundleVersion"),
        )
    };
    // brew's BundleVersion drops a trailing " (<build>)" from the short
    // version: "1.2.1 (300)" with build "300" is "1.2.1".
    let short = match (short, &build) {
        (Some(short), Some(build)) => short
            .strip_suffix(&format!("({build})"))
            .map_or(Some(short.clone()), |rest| {
                present(rest.trim_end().to_owned())
            }),
        (short, _) => short,
    };
    Some((short, build))
}

/// The bundle of a cask's only `app` artifact, or `None` with no app or
/// more than one (brew's `artifacts.one?(Artifact::App)`).
pub fn single_app(artifacts: &[Artifact], appdir: &Path) -> Option<PathBuf> {
    let mut apps = artifacts.iter().filter(|artifact| artifact.key == "app");
    let (Some(app), None) = (apps.next(), apps.next()) else {
        return None;
    };
    let source = app.source().ok()?;
    let name = app
        .target()
        .unwrap_or_else(|| source.rsplit('/').next().unwrap_or(source));
    Some(appdir.join(name))
}

/// brew's `Cask#outdated_version` for an `auto_updates` cask whose installed
/// version differs from `current`. A cask with exactly one app is outdated
/// only when that app is older than `current`, also with `--greedy`, so an
/// app that updated itself is not reinstalled. Other `auto_updates` casks
/// are outdated only with `--greedy`/`--greedy-auto-updates`. `metadata` is
/// the cask's `Caskroom/<token>/.metadata` directory.
pub fn auto_updates_outdated(
    raw_artifacts: &[serde_json::Value],
    metadata: &Path,
    installed: &str,
    current: &str,
    greedy: bool,
) -> bool {
    auto_updates_status(raw_artifacts, metadata, installed, current, greedy, false)
        == AppStatus::Outdated
}

/// Only positive evidence of a self-update can advance an installed receipt.
/// An unreadable or ambiguous bundle is current for upgrade purposes alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AppStatus {
    Current,
    Outdated,
    SelfUpdated,
}

impl AppStatus {
    fn from_outdated(outdated: bool) -> Self {
        if outdated {
            Self::Outdated
        } else {
            Self::Current
        }
    }
}

/// The upgrade planner also checks for self-updates when upgrades are disabled.
pub fn auto_updates_status(
    raw_artifacts: &[serde_json::Value],
    metadata: &Path,
    installed: &str,
    current: &str,
    greedy: bool,
    check_self_update: bool,
) -> AppStatus {
    let apps = raw_artifacts
        .iter()
        .filter(|artifact| artifact.get(0).and_then(|key| key.as_str()) == Some(":app"))
        .count();
    if apps != 1 || current == "latest" {
        return AppStatus::from_outdated(greedy);
    }
    let upgrade = greedy || std::env::var_os("HOMEBREW_NO_UPGRADE_AUTO_UPDATES_CASKS").is_none();
    if !upgrade && !check_self_update {
        return AppStatus::Current;
    }
    let status = app_status(metadata, raw_artifacts, installed, current);
    if !upgrade && status == AppStatus::Outdated {
        AppStatus::Current
    } else {
        status
    }
}

fn app_status(
    metadata: &Path,
    raw_artifacts: &[serde_json::Value],
    installed: &str,
    current: &str,
) -> AppStatus {
    let receipt =
        crate::cask::state::read_json(&metadata.join("INSTALL_RECEIPT.json")).unwrap_or_default();
    let appdir = crate::cask::state::read_json(&metadata.join("config.json"))
        .map(|value| crate::cask::CaskConfig::from_json(&value))
        .unwrap_or_else(|| crate::cask::CaskConfig::defaults(&crate::cask::home()))
        .dir("appdir");
    // For an old install without a receipt the current record can still
    // help detect an upgrade. A refresh always requires installed evidence.
    let artifacts = crate::cask::state::receipt_artifacts(&receipt).unwrap_or_else(|| {
        let placeholders = crate::cask::record::Placeholders {
            appdir: appdir.to_string_lossy().into_owned(),
            prefix: String::new(),
            cellar: String::new(),
            home: crate::cask::home().to_string_lossy().into_owned(),
        };
        raw_artifacts
            .iter()
            .filter_map(|tuple| Artifact::from_api(tuple, &placeholders))
            .collect()
    });
    let Some(app) = single_app(&artifacts, &appdir).and_then(|app| bundle_versions(&app)) else {
        return AppStatus::Current;
    };
    bundle_status(installed, current, &app, &recorded_versions(&receipt))
}

pub(crate) fn recorded_versions(receipt: &serde_json::Value) -> AppVersions {
    let field = |key: &str| {
        receipt
            .pointer(&format!("/source/{key}"))
            .and_then(|value| value.as_str())
            .map(str::to_owned)
    };
    (field("bundle_short_version"), field("bundle_version"))
}

/// Dot-separated numbers such as 4.1.4, the only versions brew orders by
/// their parts.
fn is_plain(text: &str) -> bool {
    text.split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

/// brew's `compare_version_strings`: only versions with the same number of
/// dot-separated parts are compared.
fn compare_strings(first: Option<&str>, second: &str) -> Option<Ordering> {
    let first = first.filter(|first| !first.trim().is_empty())?;
    if second.trim().is_empty() || first.split('.').count() != second.split('.').count() {
        return None;
    }
    Some(Version::new(first).compare(&Version::new(second)))
}

fn less(first: &str, second: &str) -> bool {
    Version::new(first).compare(&Version::new(second)) == Ordering::Less
}

/// brew's `recorded_version_outdated?`: the installed version against
/// `current`; for `short,build` versions the short versions first, then the
/// builds.
fn recorded_outdated(installed: &str, current: &str) -> bool {
    let mut recorded = installed.split(',');
    let (short, build) = (recorded.next().unwrap_or(""), recorded.next().unwrap_or(""));
    let mut tap = current.split(',');
    let tap_short = tap.next().unwrap_or("");
    let tap_builds: Vec<&str> = tap.collect();
    if [short, build, tap_short]
        .iter()
        .any(|part| part.trim().is_empty())
        || tap_builds.is_empty()
    {
        return less(installed, current);
    }
    match Version::new(short).compare(&Version::new(tap_short)) {
        Ordering::Equal => tap_builds.iter().all(|tap_build| less(build, tap_build)),
        order => order == Ordering::Less,
    }
}

/// brew's `auto_updates_bundle_outdated?` once the app's versions are read:
/// whether an app that reports `app` is older than the cask version
/// `current`. `recorded` holds what the app reported at install; it tells an
/// app that kept the cask's version scheme from one that updated itself.
pub fn bundle_outdated(
    installed: &str,
    current: &str,
    app: &AppVersions,
    recorded: &AppVersions,
) -> bool {
    bundle_status(installed, current, app, recorded) == AppStatus::Outdated
}

pub(crate) fn bundle_status(
    installed: &str,
    current: &str,
    app: &AppVersions,
    recorded: &AppVersions,
) -> AppStatus {
    // brew ignores the placeholder versions "0" and "0.0".
    let short = app.0.as_deref().filter(|v| !["0", "0.0"].contains(v));
    let raw_build = app.1.as_deref().filter(|v| !["0", "0.0"].contains(v));
    let reported: Vec<&str> = [short, raw_build].into_iter().flatten().collect();
    if reported.is_empty() {
        return AppStatus::Current;
    }
    let mut exact: Vec<String> = reported.iter().map(|value| (*value).to_owned()).collect();
    exact.push(reported.join(","));
    exact.push(reported.join("-"));
    let tap_versions: Vec<&str> = current.split(',').collect();
    let tap_builds = &tap_versions[1..];
    let mut build = raw_build;
    if !tap_builds.is_empty() && tap_builds.iter().all(|tap_build| is_plain(tap_build)) {
        // JetBrains apps prefix the numeric build with a product code (PS-263.1).
        build = raw_build.map(|raw| {
            raw.split_once('-')
                .filter(|(code, rest)| {
                    !code.is_empty()
                        && code.bytes().all(|byte| byte.is_ascii_uppercase())
                        && is_plain(rest)
                })
                .map_or(raw, |(_, rest)| rest)
        });
        if tap_builds.len() == 1 {
            exact.push(
                [short, build]
                    .into_iter()
                    .flatten()
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }
    }
    if exact.iter().any(|version| version == current) {
        // An unchanged bundle can match the catalog by coincidence (for
        // example, its build number equals the new release number).
        return if recorded != app && recorded_outdated(installed, current) {
            AppStatus::SelfUpdated
        } else {
            AppStatus::Current
        };
    }
    let tap_short = tap_versions
        .first()
        .copied()
        .filter(|short| !short.trim().is_empty())
        .unwrap_or(current);
    let short_comparison = compare_strings(short, tap_short);
    if !tap_builds.is_empty() && short_comparison == Some(Ordering::Equal) {
        let comparisons: Vec<Option<Ordering>> = tap_builds
            .iter()
            .map(|tap_build| compare_strings(build, tap_build))
            .collect();
        if comparisons
            .iter()
            .any(|order| matches!(order, Some(Ordering::Equal | Ordering::Greater)))
        {
            return AppStatus::Current;
        }
        if comparisons
            .iter()
            .all(|order| *order == Some(Ordering::Less))
        {
            return AppStatus::Outdated;
        }
    }
    // An app that still reports the versions recorded at install, or the
    // recorded short version and build, keeps the cask's version scheme.
    let mut recorded_parts = installed.split(',');
    let recorded_short = recorded_parts.next();
    let recorded_build_matches = recorded_parts.next().is_some_and(|recorded_build| {
        recorded_short == short
            && (raw_build == Some(recorded_build) || build == Some(recorded_build))
    });
    if recorded == app || recorded_build_matches {
        return AppStatus::from_outdated(recorded_outdated(installed, current));
    }
    // Beyond exact matches, only trust a strictly newer plain version
    // with the same number of components in all three versions. In
    // particular, a prerelease or one of several builds isn't proof.
    if short_comparison == Some(Ordering::Greater)
        && short.is_some_and(is_plain)
        && is_plain(current)
        && is_plain(installed)
        && compare_strings(Some(installed), current) == Some(Ordering::Less)
    {
        return AppStatus::SelfUpdated;
    }

    AppStatus::from_outdated(bundle_version_outdated(
        installed,
        short,
        build,
        &tap_versions,
        tap_short,
        short_comparison,
    ))
}

fn bundle_version_outdated(
    installed: &str,
    short: Option<&str>,
    build: Option<&str>,
    tap_versions: &[&str],
    tap_short: &str,
    short_comparison: Option<Ordering>,
) -> bool {
    // Some apps split a cask version like 2.61-2057 across the two fields.
    if let (Some(short), Some(build)) = (short, build) {
        let combined = format!("{short}-{build}");
        let comparisons: Vec<Ordering> = tap_versions
            .iter()
            .filter_map(|candidate| compare_strings(Some(&combined), candidate))
            .collect();
        if comparisons.contains(&Ordering::Equal)
            || (!comparisons.is_empty() && !comparisons.contains(&Ordering::Less))
            || (comparisons.is_empty()
                && short == tap_short.rsplit_once('-').map_or("", |(head, _)| head))
        {
            return false;
        }
    }
    if compare_strings(build, tap_short) == Some(Ordering::Equal) {
        return false;
    }
    if let Some(order) = short_comparison {
        return order == Ordering::Less;
    }
    if tap_versions.len() == 1 && short == Some(installed) {
        return less(installed, tap_short);
    }
    let build_comparisons: Vec<Ordering> = tap_versions
        .iter()
        .filter_map(|candidate| compare_strings(build, candidate))
        .collect();
    if build_comparisons.contains(&Ordering::Equal) {
        return false;
    }
    let short_segments: Vec<&str> = short.map_or_else(Vec::new, |short| short.split('.').collect());
    let tap_segments: Vec<&str> = tap_short.split('.').collect();
    // A single number may identify the build; prefer a comparable build then.
    if build_comparisons.is_empty() || (short_segments.len() > 1 && tap_segments.len() > 1) {
        let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
        for (part, tap) in short_segments.iter().zip(&tap_segments) {
            if !digits(part) || !digits(tap) {
                break;
            }
            // Integer order without overflow: fewer digits is smaller.
            let (part, tap) = (part.trim_start_matches('0'), tap.trim_start_matches('0'));
            match (part.len(), part).cmp(&(tap.len(), tap)) {
                Ordering::Greater => return false,
                Ordering::Less => {
                    return build_comparisons
                        .iter()
                        .all(|order| *order == Ordering::Less);
                }
                Ordering::Equal => {}
            }
        }
    }
    build_comparisons.contains(&Ordering::Less)
}

/// Shared by `outdated` and the upgrade planner. Neither downloads a cask to
/// check it. For `:latest`, the upgrade compares checksums after fetching.
/// Read the app and receipt only for versioned, self-updating casks.
pub(crate) fn cask_candidate(
    flags: u32,
    installed: &str,
    current: &str,
    greedy: Greedy,
    check_auto_updates: impl FnOnce(bool) -> AppStatus,
) -> AppStatus {
    if flags & cask_flags::DISABLED != 0 || current.is_empty() {
        return AppStatus::Current;
    }
    if flags & cask_flags::VERSION_LATEST != 0 || current == "latest" {
        return AppStatus::from_outdated(greedy.all || greedy.latest);
    }
    if installed == current {
        AppStatus::Current
    } else if flags & cask_flags::AUTO_UPDATES != 0 {
        check_auto_updates(greedy.all || greedy.auto_updates)
    } else {
        AppStatus::Outdated
    }
}

/// The outdated entry of an installed cask, or `None` when current.
pub fn cask(
    index: &Index,
    installed: &InstalledCask,
    id: CaskId,
    greedy: Greedy,
) -> Option<Outdated> {
    let flags = index.cask_flags(id);
    let current = index.cask_version(id);
    let outdated = cask_candidate(flags, &installed.version, current, greedy, |greedy_auto| {
        let raw_artifacts = index
            .cask_record(id)
            .map(|record| record.raw_artifacts)
            .unwrap_or_default();
        // `.metadata/<version>/<timestamp>` → `.metadata`
        let metadata = installed
            .metadata_dir
            .parent()
            .and_then(Path::parent)
            .unwrap_or(&installed.metadata_dir);
        auto_updates_status(
            &raw_artifacts,
            metadata,
            &installed.version,
            current,
            greedy_auto,
            false,
        )
    });
    (outdated == AppStatus::Outdated).then(|| Outdated {
        name: installed.token.clone(),
        installed_versions: vec![installed.version.clone()],
        current_version: current.to_owned(),
        pinned: installed.pinned.is_some(),
        pinned_version: installed.pinned.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// brew's BundleVersion drops a trailing " (<build>)" from the short version.
    #[test]
    fn bundle_versions_drop_the_build_from_the_short_version() {
        let dir = tempfile::tempdir().unwrap();
        let plist = |short: &str, build: &str| {
            let app = dir.path().join(format!("{short}-{build}.app"));
            std::fs::create_dir_all(app.join("Contents")).unwrap();
            std::fs::write(
                app.join("Contents/Info.plist"),
                format!(
                    "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
                     <key>CFBundleShortVersionString</key><string>{short}</string>\
                     <key>CFBundleVersion</key><string>{build}</string></dict></plist>\n"
                ),
            )
            .unwrap();
            bundle_versions(&app).unwrap()
        };
        let some = |text: &str| Some(text.to_owned());
        assert_eq!(plist("1.2.1 (300)", "300"), (some("1.2.1"), some("300")));
        assert_eq!(
            plist("1.2.1 (299)", "300"),
            (some("1.2.1 (299)"), some("300"))
        );
        assert_eq!(plist("(300)", "300"), (None, some("300")));
        assert!(bundle_outdated(
            "1.2.1,300",
            "1.2.1,456",
            &plist("1.2.1 (300)", "300"),
            &(None, None)
        ));
    }
    use crate::config::{Arch, Os, Paths, Platform};

    const PAYLOAD: &str = r#"{"metadata":{"homebrew_version":"7.0.0","bottle_tag":"arm64_sequoia","generated_at":1},
"formulae":{"foo":{"desc":"Foo","stable_version":"1.2","revision":1},
"gone":{"desc":"Gone","stable_version":"2.0","disable_args":{":date":"2000-01-01",":because":":unmaintained"}}},
"casks":{"app":{"names":["App"],"desc":"An app","version":"2.0"},
"selfupdating":{"names":["Self"],"version":"3.0","auto_updates":true}},
"formula_aliases":{},"formula_renames":{},"cask_renames":{},"formula_tap_migrations":{},"cask_tap_migrations":{}}"#;

    fn setup() -> (tempfile::TempDir, Paths, Index) {
        let dir = tempfile::tempdir().unwrap();
        let platform = Platform {
            os: Os::Macos,
            arch: Arch::Arm64,
            macos_version: Some((15, 0)),
        };
        let index_path = dir.path().join("index");
        crate::index::write(&index_path, PAYLOAD, &platform, (1, 2)).unwrap();
        let mut paths = Paths::from_env(&platform);
        paths.prefix = dir.path().join("prefix");
        paths.cellar = paths.prefix.join("Cellar");
        paths.caskroom = paths.prefix.join("Caskroom");
        (dir, paths, Index::open(&index_path).unwrap())
    }

    fn keg(paths: &Paths, name: &str, version: &str, link: bool) {
        std::fs::create_dir_all(paths.cellar.join(name).join(version)).unwrap();
        if link {
            std::fs::create_dir_all(paths.opt()).unwrap();
            let _ = std::fs::remove_file(paths.opt().join(name));
            std::os::unix::fs::symlink(
                format!("../Cellar/{name}/{version}"),
                paths.opt().join(name),
            )
            .unwrap();
        }
    }

    #[test]
    fn older_linked_keg_is_outdated_and_current_one_is_not() {
        let (_dir, paths, index) = setup();
        let foo = index.formula_id("foo").unwrap();
        keg(&paths, "foo", "1.1", true);
        let rack = Rack::read(&paths, "foo").unwrap();
        let entry = formula(&index, &rack, foo).unwrap();
        assert_eq!(entry.installed_versions, ["1.1"]);
        assert_eq!(entry.current_version, "1.2_1");
        keg(&paths, "foo", "1.2_1", true);
        let rack = Rack::read(&paths, "foo").unwrap();
        assert!(formula(&index, &rack, foo).is_none());
    }

    #[test]
    fn unlinked_current_keg_is_outdated_unless_pinned() {
        let (_dir, paths, index) = setup();
        let foo = index.formula_id("foo").unwrap();
        keg(&paths, "foo", "1.2_1", false);
        let rack = Rack::read(&paths, "foo").unwrap();
        assert!(formula(&index, &rack, foo).is_some());
        std::fs::create_dir_all(paths.pinned()).unwrap();
        std::os::unix::fs::symlink("../../../Cellar/foo/1.2_1", paths.pinned().join("foo"))
            .unwrap();
        let rack = Rack::read(&paths, "foo").unwrap();
        assert!(formula(&index, &rack, foo).is_none());
    }

    #[test]
    fn disabled_formulae_are_never_outdated() {
        let (_dir, paths, index) = setup();
        let gone = index.formula_id("gone").unwrap();
        keg(&paths, "gone", "1.0", true);
        let rack = Rack::read(&paths, "gone").unwrap();
        assert!(formula(&index, &rack, gone).is_none());
    }

    fn install_cask(paths: &Paths, token: &str, version: &str) -> InstalledCask {
        let casks = paths
            .caskroom
            .join(token)
            .join(".metadata")
            .join(version)
            .join("20260101000000.000")
            .join("Casks");
        std::fs::create_dir_all(&casks).unwrap();
        std::fs::write(casks.join(format!("{token}.json")), "{}").unwrap();
        std::fs::create_dir_all(paths.caskroom.join(token).join(version)).unwrap();
        InstalledCask::read(paths, token).unwrap()
    }

    #[test]
    fn casks_compare_version_strings_and_skip_auto_updates() {
        let (_dir, paths, index) = setup();
        let app = install_cask(&paths, "app", "1.0");
        let entry = cask(
            &index,
            &app,
            index.cask_id("app").unwrap(),
            Greedy::default(),
        )
        .unwrap();
        assert_eq!(entry.installed_versions, ["1.0"]);
        assert_eq!(entry.current_version, "2.0");
        let selfupdating = install_cask(&paths, "selfupdating", "1.0");
        let id = index.cask_id("selfupdating").unwrap();
        assert!(cask(&index, &selfupdating, id, Greedy::default()).is_none());
        assert!(
            cask(
                &index,
                &selfupdating,
                id,
                Greedy {
                    all: true,
                    ..Greedy::default()
                }
            )
            .is_some()
        );
    }

    #[test]
    fn a_current_bundle_is_not_always_a_self_update() {
        use AppStatus::{Current, Outdated, SelfUpdated};
        let some = |s: &str| (!s.is_empty()).then(|| s.to_owned());
        for (old, new, short, build, expected) in [
            ("2.0", "3.0", "3.0", "300", SelfUpdated),
            ("2.0", "3.0", "3.1", "310", SelfUpdated),
            ("2.0", "3.0-300", "3.0", "300", SelfUpdated),
            ("2.0", "3.0,300", "3.0", "PS-300", SelfUpdated),
            ("2.0,299", "2.0,300", "2.0", "300", SelfUpdated),
            ("299", "300", "", "300", SelfUpdated),
            ("2.0", "3.0,300", "3.0", "PS-301", Current),
            ("2.0", "3.0,300,301", "3.0", "300", Current),
            ("2.0", "3.0,300", "3.0", "", Current),
            ("2.0", "3.0", "3.0 EAP 1", "301", Current),
            ("2.0", "3.0", "3.1.0", "310", Current),
            ("2", "3.0", "3.1", "310", Current),
            ("2.0", "3.0", "0", "0.0", Current),
            ("4.0", "3.0", "3.0", "300", Current),
            ("3.0,301", "3.0,300", "3.0", "300", Current),
            ("2.0", "3.0", "2.1", "210", Outdated),
        ] {
            assert_eq!(
                bundle_status(old, new, &(some(short), some(build)), &(None, None)),
                expected,
                "{old} -> {new}, {short}/{build}"
            );
        }
        let same_build = (some("2"), some("3"));
        assert_eq!(bundle_status("2", "3", &same_build, &same_build), Current);
        let unchanged = (some("3.1"), some("310"));
        assert_eq!(
            bundle_status("2.0", "3.0", &unchanged, &unchanged),
            Outdated
        );
    }

    /// The cases of brew's `cask_spec.rb` ("outdated auto-updating versioned
    /// casks with bundle metadata"): installed (receipt) version, cask
    /// version, the app's short version and build, the versions recorded at
    /// install, and whether brew calls the cask outdated.
    #[test]
    fn bundle_rules_match_brew() {
        // (installed, cask version, app short, app build, recorded short,
        // recorded build, outdated); "" is a version the app did not report.
        #[rustfmt::skip]
        let cases: &[(&str, &str, &str, &str, &str, &str, bool)] = &[
            ("2.57", "2.61", "2.57", "2057", "", "", true),
            ("2.57", "2.61,3000", "2.61", "2061", "", "", true),
            ("2.57", "2.61,3000,2057", "2.61", "2057", "", "", false),
            ("2.57", "2.61", "2.62", "2057", "", "", false),
            ("2.57", "2026.3.0.1,263.7307.352", "2026.3.0.1", "PS-263.7307.351", "", "", true),
            ("2.57", "2026.3.0.1,263.7307.352", "2026.3.0.1", "PS-263.7307.352", "", "", false),
            ("2.57", "2026.3.0.1,263.7307.352", "2026.3.0.1", "PS-263.7307.353", "", "", false),
            ("2.57", "2.61", "2.61", "2057", "", "", false),
            ("2.57", "2057", "2.61", "2057", "", "", false),
            ("2.57-2056", "2.61-2057", "2.61", "2057", "", "", false),
            ("3.6.3-931da4a1", "3.6.4-28955b81", "3.6.4", "3.6.4", "", "", false),
            ("2.57-2056", "2.61-2057", "2.61", "2058", "", "", false),
            ("2.57-2056", "2.61-2057", "2.61", "2056", "", "", true),
            ("2.57", "2.61,2057", "2057", "3000", "", "", false),
            ("2.57", "2.61,2056,2055", "2.61", "2057", "", "", false),
            // The app's metadata cannot be read.
            ("2.57", "2.61", "", "", "", "", false),
            ("2.57", "2.61,3000", "", "2057", "", "", true),
            ("2025.816.0", "2026.406.0", "", "0.0", "", "", false),
            ("2.3", "2.4.5", "2.4", "200", "", "", false),
            ("7.1.4", "7.3", "7.2.1", "7224", "", "", true),
            ("800", "820", "2026.5.1", "810", "", "", true),
            ("2026.3", "2026.4", "7.2.1", "2026.5", "", "", false),
            ("158.0", "158.0.1", "158.0", "15826.10.13", "", "", true),
            ("156.0.1", "157.0", "156.0.1", "15626.9.20", "", "", true),
            ("158.0", "158.0.1", "159.0", "42.1.0", "", "", false),
            ("1.0", "1.0.1,3000", "1.0", "3000", "", "", false),
            ("158.0.1", "158.0", "158.0.1", "15826.10.20", "", "", false),
            ("2.61,2057", "2.61,2058", "2.61", "2057", "", "", true),
            ("3.0,9809", "3.0.1,9900", "3.0", "9809", "", "", true),
            ("3.0.1,9900", "3.0,9809", "3.0.1", "9900", "", "", false),
            ("3.0,9809", "3.0.0,9900", "3.0", "9809", "", "", true),
            ("3.0,9809", "3.0.0,9900,9809", "3.0", "9809", "", "", false),
            ("2.61,2057.0", "2.61,2058", "2.61", "2057.0", "", "", true),
            ("2.61,2057.0", "2.61,2058,2057.0", "2.61", "2057.0", "", "", false),
            ("2.61,2057.0", "2.61,2058,2056.0", "2.61", "2057.0", "", "", false),
            ("2.61,2057", "2.61,2056", "2.61", "2057", "", "", false),
            ("2.61,PS-2057.0", "2.61,2058", "2.61", "PS-2057.0", "", "", true),
            ("2.61,2057.0", "2.61,2058", "2.61", "PS-2057.0", "", "", true),
            ("2.61,2056", "2.61,2058", "2.61", "2057", "", "", true),
            // Brave reports 158.1.100.59 for its cask version 1.100.59.0,200.59.
            ("1.100.59.0,200.59", "1.100.62.0,200.62", "158.1.100.59", "200.59", "158.1.100.59", "200.59", true),
            ("1.100.59.0,200.59", "1.100.62.0,200.62", "158.1.100.65", "200.65", "158.1.100.59", "200.59", false),
            // An app whose own scheme differs from the cask's is still behind
            // while it reports what it reported at install.
            ("12.1", "12.2", "2024.5", "100", "2024.5", "100", true),
        ];
        let given = |value: &str| (!value.is_empty()).then(|| value.to_owned());
        for &(installed, current, short, build, recorded_short, recorded_build, expected) in cases {
            assert_eq!(
                bundle_outdated(
                    installed,
                    current,
                    &(given(short), given(build)),
                    &(given(recorded_short), given(recorded_build)),
                ),
                expected,
                "installed {installed}, cask {current}, app {short:?}/{build:?}"
            );
        }
    }
}
