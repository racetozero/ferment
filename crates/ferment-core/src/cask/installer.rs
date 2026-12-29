//! Install, upgrade, reinstall, uninstall, zap and outdated for one cask.
//!
//! Install order (brew `Cask::Installer#install`): checks, then (for an
//! installed cask) remove the old artifacts and move the old version aside
//! as `<version>.upgrading`, stage the download into
//! `Caskroom/<token>/<version>`, write the caskfile, install artifacts in
//! rank order, write `config.json` and the receipt. Any failure removes what
//! was installed and puts the old version back.

use super::approval::Approvals;
use super::artifacts::{self, Env};
use super::fetch::{FetchJob, Fetched};
use super::record::{self, Artifact, Placeholders};
use super::{CaskConfig, CaskOptions, container, directives, state, system};
use crate::api::CaskRecord;
use crate::config::Config;
use crate::index::{Index, cask_flags};
use crate::ui;
use anyhow::{Context as _, Result, bail};
use serde_json::{Map, Value, json};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Install,
    Reinstall,
    Upgrade,
}

/// Facts from the package index recorded in the receipt.
#[derive(Debug, Clone)]
pub struct Meta {
    pub homebrew_version: String,
    pub tap_git_head: Option<String>,
    /// The API file the record came from.
    pub source_path: PathBuf,
}

impl Meta {
    pub fn from_index(config: &Config, index: &Index) -> Meta {
        Meta {
            homebrew_version: index.meta.homebrew_version.clone(),
            tap_git_head: Some(index.meta.cask_tap_git_head.clone())
                .filter(|head| !head.is_empty()),
            source_path: crate::index::jws_path(
                &config.paths.api_cache(),
                &config.platform.bottle_tag(),
            ),
        }
    }
}

/// A cask record resolved for this machine and these flags.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub token: String,
    pub record: CaskRecord,
    pub language: Option<String>,
    pub config: CaskConfig,
    pub placeholders: Placeholders,
    pub artifacts: Vec<Artifact>,
    pub url_kwargs: Map<String, Value>,
    pub container: Option<Map<String, Value>>,
    /// The cask's Ruby file, when it has flight blocks to run.
    pub ruby_source: Option<String>,
}

fn reason_text(args: Option<&Value>) -> String {
    let because = args
        .and_then(|args| args.get(":because"))
        .and_then(Value::as_str)
        .unwrap_or("");
    match because.trim_start_matches(':') {
        "discontinued" => "is discontinued upstream".to_owned(),
        "moved_to_mas" => "is now exclusively distributed on the Mac App Store".to_owned(),
        "no_longer_available" => "is no longer available upstream".to_owned(),
        "no_longer_meets_criteria" => {
            "no longer meets the criteria for acceptable casks".to_owned()
        }
        "unmaintained" => "is not maintained upstream".to_owned(),
        "unsigned" => "is unsigned or does not meet signature requirements".to_owned(),
        "fails_gatekeeper_check" => "does not pass the macOS Gatekeeper check".to_owned(),
        "unreachable" => "is no longer reliably reachable upstream".to_owned(),
        "" => "is no longer supported".to_owned(),
        other if because.starts_with(':') => other.replace('_', " "),
        other => other.to_owned(),
    }
}

impl Prepared {
    /// Whether the cask has Ruby flight blocks (`preflight`, ...).
    pub fn has_ruby_blocks(&self) -> bool {
        self.artifacts.iter().any(|artifact| {
            matches!(
                artifact.key.as_str(),
                "preflight" | "postflight" | "uninstall_preflight" | "uninstall_postflight"
            )
        })
    }

    /// Parse the record, pick the language, and build the effective config
    /// (saved settings of an installed version, `HOMEBREW_CASK_OPTS`, flags).
    pub fn new(
        config: &Config,
        token: &str,
        json: &[u8],
        options: &CaskOptions,
    ) -> Result<Prepared> {
        let home = super::home();
        let saved = state::read_config(&config.paths, token);
        let mut cask_config = CaskConfig::for_install(&home, saved.as_ref(), options);
        let mut detected = None;
        let (record, language) = record::load(json, token, || {
            let mut languages = cask_config.languages();
            if languages.is_empty() {
                languages = record::system_languages();
                detected = Some(languages.clone());
            }
            languages
        })?;
        if let Some(languages) = detected {
            cask_config
                .default
                .insert("languages".into(), json!(languages));
        }
        let placeholders = Placeholders {
            appdir: cask_config.dir("appdir").to_string_lossy().into_owned(),
            prefix: config.paths.prefix.to_string_lossy().into_owned(),
            cellar: config.paths.cellar.to_string_lossy().into_owned(),
            home: home.to_string_lossy().into_owned(),
        };
        let mut artifacts = record::artifacts(&record, &placeholders);
        // Flight blocks of one kind all run at the first one's place.
        let mut flights: Vec<String> = Vec::new();
        artifacts.retain(|artifact| {
            let flight = matches!(
                artifact.key.as_str(),
                "preflight" | "postflight" | "uninstall_preflight" | "uninstall_postflight"
            );
            if !flight || !flights.contains(&artifact.key) {
                flights.push(artifact.key.clone());
                true
            } else {
                false
            }
        });
        let object =
            |value: Option<&Value>| match value.map(|value| record::decode(value, &placeholders)) {
                Some(Value::Object(map)) => Some(map),
                _ => None,
            };
        let url_kwargs = object(record.url_kwargs.as_ref()).unwrap_or_default();
        let container = object(record.container_args.as_ref());
        Ok(Prepared {
            token: token.to_owned(),
            record,
            language,
            config: cask_config,
            placeholders,
            artifacts,
            url_kwargs,
            container,
            ruby_source: None,
        })
    }

    pub fn version(&self) -> &str {
        self.record.version()
    }

    /// brew's install prelude: disabled, deprecated, macOS, architecture
    /// and sudo checks.
    pub fn check(&self, config: &Config) -> Result<()> {
        let token = &self.token;
        if self.record.is_disabled() {
            bail!(
                "{token} has been disabled because it {}! Look for a replacement with `fm search {token}`",
                reason_text(self.record.disable_args.as_ref())
            );
        }
        if self.record.is_deprecated() {
            ui::warn(&format!(
                "{token} has been deprecated because it {}.",
                reason_text(self.record.deprecate_args.as_ref())
            ));
        }
        record::check_macos(
            token,
            self.record.depends_on_args.as_ref(),
            config.platform.macos_version.map(|(major, _)| major),
        )?;
        record::check_arch(
            token,
            self.record.depends_on_args.as_ref(),
            config.platform.arch,
        )?;
        if !system::sudo_allowed()
            && let Some(artifact) = self
                .artifacts
                .iter()
                .find(|artifact| artifact.requires_sudo())
        {
            bail!(
                "{token}: The {} artifact requires sudo, but sudo is unavailable or HOMEBREW_NO_SUDO is set.\nUnset HOMEBREW_NO_SUDO to install it",
                artifact.key
            );
        }
        Ok(())
    }

    /// Tokens of casks this one conflicts with.
    pub fn conflicts(&self) -> Vec<String> {
        self.record
            .conflicts_with_args
            .as_ref()
            .and_then(|args| args.get(":cask"))
            .map(|value| match value {
                Value::Array(list) => list
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect(),
                Value::String(one) => vec![one.clone()],
                _ => Vec::new(),
            })
            .unwrap_or_default()
    }

    /// `depends_on cask:` and `depends_on formula:` names.
    pub fn dependencies(&self, key: &str) -> Vec<String> {
        let decoded = self
            .record
            .depends_on_args
            .as_ref()
            .map(|value| record::decode(value, &self.placeholders));
        match decoded.as_ref().and_then(|args| args.get(key)) {
            Some(Value::Array(list)) => list
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect(),
            Some(Value::String(one)) => vec![one.clone()],
            _ => Vec::new(),
        }
    }

    pub fn fetch_job(&self, options: &CaskOptions) -> Result<FetchJob> {
        let token = &self.token;
        let url = self.record.url().with_context(|| format!("Cask '{token}' has no download URL for this platform. Run `fm update` and try again"))?;
        let sha256 = match self.record.sha256.as_deref() {
            None => bail!(
                "Cask '{token}' does not have a sha256 checksum defined for this platform. It may not support this macOS version or architecture; see `fm info --cask {token}`"
            ),
            Some(":no_check") => None,
            Some(sha) => Some(sha.to_owned()),
        };
        if sha256.is_none() && options.require_sha {
            bail!(
                "Cask '{token}' does not have a sha256 checksum defined and was not installed.\nThis means you have the --require-sha option set, perhaps in your HOMEBREW_CASK_OPTS. Remove it to install this cask"
            );
        }
        Ok(FetchJob {
            token: token.clone(),
            version: self.version().to_owned(),
            url: url.to_owned(),
            sha256,
            url_kwargs: self.url_kwargs.clone(),
            quarantine: options.quarantine,
        })
    }

    /// The caveats text, if any.
    pub fn caveats(&self) -> Option<String> {
        let mut text = self
            .record
            .raw_caveats
            .as_deref()
            .map(|caveats| self.placeholders.expand(caveats))
            .unwrap_or_default();
        let rosetta_missing = cfg!(target_arch = "aarch64")
            && !Path::new("/Library/Apple/usr/libexec/oah/libRosettaRuntime").exists();
        if self
            .record
            .caveats_rosetta
            .as_ref()
            .is_some_and(|value| value.as_bool() != Some(false))
            && rosetta_missing
        {
            text.push_str(&format!(
                "{} is built for Intel macOS and so requires Rosetta 2 to be installed.\nYou can install Rosetta 2 with:\n  softwareupdate --install-rosetta --agree-to-license\nNote that it is very difficult to remove Rosetta 2 once it is installed.\n",
                self.token
            ));
        }
        (!text.trim().is_empty()).then_some(text)
    }
}

/// An installed version moved aside during an upgrade or reinstall.
struct Previous {
    version: String,
    artifacts: Vec<Artifact>,
    config: CaskConfig,
    staged_backup: PathBuf,
    metadata_backup: PathBuf,
    quit: Vec<String>,
    approvals: Option<Approvals>,
    on_request: Option<bool>,
}

/// Put back `<version>.upgrading` backups that an upgrade stopped by a
/// crash or Ctrl-C left behind, when nothing replaced them. Holding the
/// cask lock means no upgrade of this cask is running.
fn recover_backups(paths: &crate::config::Paths, token: &str) {
    for dir in [
        paths.caskroom.join(token),
        state::metadata_dir(paths, token),
    ] {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some(version) = name.strip_suffix(".upgrading")
                && dir.join(version).symlink_metadata().is_err()
            {
                let _ = std::fs::rename(entry.path(), dir.join(version));
            }
        }
    }
}

fn backup_path(path: &Path) -> PathBuf {
    let mut text = path.as_os_str().to_owned();
    text.push(".upgrading");
    PathBuf::from(text)
}

fn work_dir(config: &Config) -> Result<PathBuf> {
    let work = config.paths.prefix.join("var/homebrew/tmp/.caskroom");
    std::fs::create_dir_all(&work).with_context(|| {
        format!(
            "create {}. Check that you own {}",
            work.display(),
            config.paths.prefix.display()
        )
    })?;
    Ok(work)
}

/// The 4-phase uninstall order (brew `Cask::Installer#uninstall_artifacts`):
/// steps that rank before `uninstall`, then immediate directives, then the
/// other artifacts in install order, then deferred directives. Returns the
/// bundle ids of apps that were quit.
pub fn uninstall_phases(env: &Env<'_>, list: &[Artifact], zap: bool) -> Result<Vec<String>> {
    let stanzas: Vec<&Artifact> = list
        .iter()
        .filter(|artifact| artifact.key == "uninstall" || (zap && artifact.key == "zap"))
        .collect();
    let uninstall_rank = record::rank("uninstall");
    let mut quit = Vec::new();
    for artifact in list
        .iter()
        .filter(|artifact| artifact.rank() < uninstall_rank)
    {
        artifacts::uninstall(env, artifact)?;
    }
    directives::dispatch(env, &stanzas, false, &mut quit)?;
    for artifact in list
        .iter()
        .filter(|artifact| artifact.rank() > uninstall_rank && artifact.key != "zap")
    {
        artifacts::uninstall(env, artifact)?;
    }
    directives::dispatch(env, &stanzas, true, &mut quit)?;
    Ok(quit)
}

/// Remove the old version's artifacts and move its files aside.
fn set_aside(
    config: &Config,
    prepared: &Prepared,
    version: &str,
    options: &CaskOptions,
    action: Action,
    temp: &Path,
) -> Result<Previous> {
    let paths = &config.paths;
    let token = prepared.token.as_str();
    let receipt = state::read_receipt(paths, token);
    let recorded = receipt.as_ref().and_then(state::receipt_artifacts);
    let saved = state::read_config(paths, token).unwrap_or_else(|| prepared.config.clone());
    let staged = paths.caskroom.join(token).join(version);
    let env = Env {
        paths,
        token,
        version,
        staged: staged.clone(),
        config: &saved,
        options,
        home: super::home(),
        auto_updates: prepared.record.auto_updates.unwrap_or(false),
        temp: temp.to_path_buf(),
        skip_missing: true,
        upgrading: true,
    };
    // Only for a quarantined upgrade of apps the receipt lists, as brew.
    let approvals =
        if action == Action::Upgrade && options.quarantine && !options.adopt && !options.dry_run {
            recorded
                .as_deref()
                .and_then(|list| Approvals::capture(&env, list))
        } else {
            None
        };
    let artifacts = recorded.unwrap_or_else(|| prepared.artifacts.clone());
    let zap = options.zap && action == Action::Reinstall;
    let quit = match uninstall_phases(&env, &artifacts, zap) {
        Ok(quit) => quit,
        Err(error) => {
            // Some artifacts may be gone already: put back what can be,
            // quietly, since the ones still in place refuse to install again.
            let reinstall = Env {
                skip_missing: false,
                upgrading: false,
                ..env
            };
            for artifact in &artifacts {
                let _ = artifacts::install(&reinstall, artifact);
            }
            return Err(error.context(format!(
                "remove {token} {version} before replacing it. Check its files, then run `fm reinstall --cask {token}`"
            )));
        }
    };
    let staged_backup = backup_path(&staged);
    let metadata = state::metadata_dir(paths, token).join(version);
    let metadata_backup = backup_path(&metadata);
    let mut moved: Vec<(&PathBuf, &PathBuf)> = Vec::new();
    for (from, to) in [(&staged, &staged_backup), (&metadata, &metadata_backup)] {
        let result = (|| -> Result<()> {
            if to.symlink_metadata().is_ok() {
                crate::install::make_writable_and_remove(to)?;
            }
            if from.symlink_metadata().is_ok() {
                std::fs::rename(from, to)
                    .with_context(|| format!("move {} aside", from.display()))?;
            }
            Ok(())
        })();
        if let Err(error) = result {
            // Both move aside or neither, so the Caskroom never holds half.
            for (from, to) in moved {
                let _ = std::fs::rename(to, from);
            }
            return Err(error);
        }
        moved.push((from, to));
    }
    let on_request = receipt
        .as_ref()
        .and_then(|receipt| receipt.get("installed_on_request"))
        .and_then(Value::as_bool);
    Ok(Previous {
        version: version.to_owned(),
        artifacts,
        config: saved,
        staged_backup,
        metadata_backup,
        quit,
        approvals,
        on_request,
    })
}

/// Put the old version back after a failed upgrade.
fn restore(
    config: &Config,
    prepared: &Prepared,
    previous: &Previous,
    options: &CaskOptions,
    temp: &Path,
) {
    let paths = &config.paths;
    let token = prepared.token.as_str();
    ui::warn(&format!("Reverting upgrade for Cask {token}"));
    let staged = paths.caskroom.join(token).join(&previous.version);
    let metadata = state::metadata_dir(paths, token).join(&previous.version);
    for (backup, original) in [
        (&previous.staged_backup, &staged),
        (&previous.metadata_backup, &metadata),
    ] {
        if original.symlink_metadata().is_ok() {
            let _ = crate::install::make_writable_and_remove(original);
        }
        let _ = std::fs::rename(backup, original);
    }
    let env = Env {
        paths,
        token,
        version: &previous.version,
        staged,
        config: &previous.config,
        options,
        home: super::home(),
        auto_updates: prepared.record.auto_updates.unwrap_or(false),
        temp: temp.to_path_buf(),
        skip_missing: false,
        upgrading: false,
    };
    for artifact in &previous.artifacts {
        if let Err(error) = artifacts::install(&env, artifact) {
            ui::warn(&format!(
                "could not restore the {} artifact of {token}: {error:#}",
                artifact.key
            ));
        }
    }
}

/// Apply `rename` stanzas inside the staged directory.
fn apply_renames(stage: &Path, renames: &[Value]) -> Result<()> {
    for pair in renames {
        let (Some(from), Some(to)) = (
            pair.get(0).and_then(Value::as_str),
            pair.get(1).and_then(Value::as_str),
        ) else {
            continue;
        };
        let pattern = super::inside(stage, from)?;
        let Some(found) = super::glob(&pattern.to_string_lossy()).into_iter().next() else {
            continue;
        };
        let target = super::inside(stage, to)?;
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::rename(&found, &target)
            .with_context(|| format!("rename {} to {}", found.display(), target.display()))?;
    }
    Ok(())
}

/// Install (or reinstall, or upgrade) one prepared cask from a verified
/// download.
pub fn install(
    config: &Config,
    prepared: &Prepared,
    fetched: &Fetched,
    action: Action,
    options: &CaskOptions,
    meta: &Meta,
    on_request: bool,
) -> Result<()> {
    let paths = &config.paths;
    let token = prepared.token.as_str();
    crate::cellar::check_package_name(token)?;
    let _lock = crate::install::package_lock(config, token, "cask")?;
    recover_backups(paths, token);
    // Ctrl-C waits until the new version is in place or the old one is back.
    let _deferred = crate::interrupt::defer();
    let version = prepared.version();
    let work = work_dir(config)?;
    let temp = tempfile::Builder::new()
        .prefix(&format!("cask-{token}-"))
        .tempdir_in(&work)
        .context("create a temporary directory")?;
    let previous = match state::installed_version(paths, token) {
        Some(old) => Some(set_aside(
            config,
            prepared,
            &old,
            options,
            action,
            temp.path(),
        )?),
        None => None,
    };
    ui::ohai(&format!("Installing Cask {token}"));
    let staged = paths.caskroom.join(token).join(version);
    let result = stage_and_install(
        config,
        prepared,
        fetched,
        options,
        meta,
        &staged,
        temp.path(),
        previous
            .as_ref()
            .and_then(|p| p.on_request)
            .unwrap_or(on_request),
    );
    match (result, previous) {
        (Ok(apps), previous) => {
            if let Some(previous) = previous {
                if let Some(approvals) = previous.approvals {
                    approvals.inherit(token, &apps);
                }
                if previous.version != version {
                    ui::ohai(&format!(
                        "Purging files for version {} of Cask {token}",
                        previous.version
                    ));
                }
                for backup in [&previous.staged_backup, &previous.metadata_backup] {
                    if backup.symlink_metadata().is_ok() {
                        let _ = crate::install::make_writable_and_remove(backup);
                    }
                }
                reopen(&previous.quit, &apps, options);
            }
            let verb = match action {
                Action::Install => "installed",
                Action::Reinstall => "reinstalled",
                Action::Upgrade => "upgraded",
            };
            let badge = if ui::emoji() {
                format!(
                    "{}  ",
                    std::env::var("HOMEBREW_INSTALL_BADGE").unwrap_or_else(|_| "🍺".to_owned())
                )
            } else {
                String::new()
            };
            crate::ui::say(format_args!("{badge}{token} was successfully {verb}."));
            Ok(())
        }
        (Err(error), previous) => {
            if staged.symlink_metadata().is_ok() {
                let _ = crate::install::make_writable_and_remove(&staged);
            }
            match previous {
                Some(previous) => {
                    if previous.version != version {
                        let _ = std::fs::remove_dir_all(
                            state::metadata_dir(paths, token).join(version),
                        );
                    }
                    restore(config, prepared, &previous, options, temp.path());
                }
                None => {
                    let _ = state::purge_version(paths, token, version);
                }
            }
            Err(error)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn stage_and_install(
    config: &Config,
    prepared: &Prepared,
    fetched: &Fetched,
    options: &CaskOptions,
    meta: &Meta,
    staged: &Path,
    temp: &Path,
    on_request: bool,
) -> Result<Vec<PathBuf>> {
    let paths = &config.paths;
    let token = prepared.token.as_str();
    let version = prepared.version();
    let stage = temp.join("stage");
    container::stage(&fetched.path, &stage, prepared.container.as_ref(), temp)?;
    let quarantine = if options.quarantine {
        xattr::get(&fetched.path, super::fetch::QUARANTINE)
            .ok()
            .flatten()
            .map(|value| String::from_utf8_lossy(&value).into_owned())
    } else {
        None
    };
    container::finalize_tree(&stage, quarantine.as_deref())?;
    apply_renames(&stage, &prepared.record.renames)?;
    super::guard(staged)?;
    if staged.symlink_metadata().is_ok() {
        crate::install::make_writable_and_remove(staged)?;
    }
    if let Some(parent) = staged.parent() {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "create {}. Check that you own {}",
                parent.display(),
                paths.caskroom.display()
            )
        })?;
    }
    std::fs::rename(&stage, staged)
        .with_context(|| format!("move the staged files into {}", staged.display()))?;

    let env = Env {
        paths,
        token,
        version,
        staged: staged.to_path_buf(),
        config: &prepared.config,
        options,
        home: super::home(),
        auto_updates: prepared.record.auto_updates.unwrap_or(false),
        temp: temp.to_path_buf(),
        skip_missing: false,
        upgrading: false,
    };
    let caskfile = state::write_caskfile(paths, token, version, &prepared.installed_json(&env)?)?;
    if let Some(source) = &prepared.ruby_source {
        let ruby = caskfile.with_extension("rb");
        std::fs::write(&ruby, source).with_context(|| format!("write {}", ruby.display()))?;
    }

    // Any error from the first artifact to the receipt undoes the artifacts
    // installed so far, so a failed install leaves no app behind.
    let mut done: Vec<(&Artifact, bool)> = Vec::new();
    let result = (|| -> Result<()> {
        for artifact in &prepared.artifacts {
            let adopted = artifacts::install(&env, artifact)?;
            done.push((artifact, adopted));
        }
        state::write_config(paths, token, &prepared.config)?;
        let metadata = state::metadata_dir(paths, token);
        if version == "latest" {
            std::fs::write(metadata.join("LATEST_DOWNLOAD_SHA256"), &fetched.sha256)?;
        }
        let cask_dependencies: Vec<(String, String)> = prepared
            .dependencies("cask")
            .into_iter()
            .map(|dep| {
                let version = state::installed_version(paths, &dep).unwrap_or_default();
                (dep, version)
            })
            .collect();
        let formula_dependencies: Vec<(String, String)> = prepared
            .dependencies("formula")
            .into_iter()
            .map(|dep| {
                let version = crate::cellar::current_keg(paths, &dep)
                    .map(|keg| keg.version)
                    .unwrap_or_default();
                (dep, version)
            })
            .collect();
        // brew's `Tab.create`: while the app reports these versions, the
        // recorded cask version is the installed one. An adopted app keeps
        // its own version, so nothing is recorded for it.
        let app_versions = if env.auto_updates
            && version != "latest"
            && !done
                .iter()
                .any(|(artifact, adopted)| *adopted && artifact.key == "app")
        {
            crate::outdated::single_app(&prepared.artifacts, &prepared.config.dir("appdir"))
                .and_then(|app| crate::outdated::bundle_versions(&app))
                .unwrap_or_default()
        } else {
            (None, None)
        };
        let receipt = state::build_receipt(&state::ReceiptInput {
            homebrew_version: &meta.homebrew_version,
            tap: prepared
                .record
                .tap_string
                .as_deref()
                .unwrap_or("homebrew/cask"),
            tap_git_head: meta.tap_git_head.as_deref(),
            version,
            source_path: &meta.source_path,
            arch: config.platform.arch_name(),
            macos_version: config.platform.macos_version,
            installed_on_request: on_request,
            artifacts: &prepared.artifacts,
            cask_dependencies: &cask_dependencies,
            formula_dependencies: &formula_dependencies,
            app_versions,
        });
        state::write_json(&metadata.join("INSTALL_RECEIPT.json"), &receipt, true)
    })();
    if let Err(error) = result {
        let revert = Env {
            skip_missing: true,
            ..env
        };
        for (artifact, adopted) in done.iter().rev() {
            if !adopted && let Err(undo) = artifacts::uninstall(&revert, artifact) {
                ui::warn(&format!(
                    "could not undo the {} artifact of {token}: {undo:#}",
                    artifact.key
                ));
            }
        }
        return Err(error);
    }
    Ok(done
        .into_iter()
        .filter(|(artifact, adopted)| artifact.key == "app" && !adopted)
        .filter_map(|(artifact, _)| env.moved_target(artifact).ok())
        .collect())
}

const LSREGISTER: &str = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";

/// Reopen apps that were quit during an upgrade.
fn reopen(ids: &[String], apps: &[PathBuf], options: &CaskOptions) {
    if ids.is_empty() {
        return;
    }
    // A bundle id can still point to the old copy, so register the new apps
    // with Launch Services first, as brew does.
    if Path::new(LSREGISTER).is_file() {
        for app in apps
            .iter()
            .filter(|path| path.symlink_metadata().is_ok_and(|meta| meta.is_dir()))
        {
            let command = system::SysCommand::new(LSREGISTER, &["-f"]).arg(app.to_string_lossy());
            if let Err(error) = system::run_checked(&command, options.dry_run, false) {
                ui::warn(&format!(
                    "Could not register {} with Launch Services ({error:#}); open it from its folder instead.",
                    app.display()
                ));
            }
        }
    }
    let noun = if ids.len() == 1 {
        "application"
    } else {
        "applications"
    };
    ui::ohai(&format!(
        "Reopening {} {noun} closed during upgrade:",
        ids.len()
    ));
    for id in ids {
        crate::ui::say(format_args!("{id}"));
        // Let Launch Services supply the user's environment.
        let command = system::SysCommand::new("/usr/bin/env", &["-i", "/usr/bin/open", "-b", id]);
        if let Err(error) = system::run_checked(&command, options.dry_run, false) {
            ui::warn(&format!(
                "Could not reopen {id} ({error:#}); open it yourself."
            ));
        }
    }
}

/// Uninstall (or zap) an installed cask from its receipt and saved config.
/// `fallback` artifacts (from the current API) are used when the receipt
/// has none.
pub fn uninstall(
    config: &Config,
    token: &str,
    options: &CaskOptions,
    zap: bool,
    fallback: Option<Vec<Artifact>>,
) -> Result<()> {
    crate::cellar::check_package_name(token)?;
    let paths = &config.paths;
    let _lock = crate::install::package_lock(config, token, "cask")?;
    recover_backups(paths, token);
    let installed = state::installed_version(paths, token);
    if installed.is_none() && !options.force {
        bail!("Cask '{token}' is not installed.");
    }
    if !options.force && state::is_pinned(paths, token) {
        bail!("{token} is pinned. You must unpin it to uninstall.");
    }
    let version = installed.unwrap_or_default();
    let receipt = state::read_receipt(paths, token);
    let recorded = receipt.as_ref().and_then(state::receipt_artifacts);
    let list = match recorded
        .clone()
        .filter(|list| !list.is_empty())
        .or(fallback)
        .or(recorded)
    {
        Some(list) => list,
        None => {
            ui::warn(&format!(
                "No uninstall artifact metadata is available for Cask '{token}'. Its files in the Caskroom are removed, but apps it moved elsewhere stay. Remove them yourself"
            ));
            Vec::new()
        }
    };
    let home = super::home();
    let saved = state::read_config(paths, token).unwrap_or_else(|| CaskConfig::defaults(&home));
    let work = work_dir(config)?;
    let temp = tempfile::Builder::new()
        .prefix(&format!("cask-{token}-"))
        .tempdir_in(&work)
        .context("create a temporary directory")?;
    let env = Env {
        paths,
        token,
        version: &version,
        staged: paths.caskroom.join(token).join(&version),
        config: &saved,
        options,
        home,
        auto_updates: false,
        temp: temp.path().to_path_buf(),
        skip_missing: true,
        upgrading: false,
    };
    if options.dry_run {
        crate::ui::say(format_args!(
            "Would {} Cask {token} ({version}) with the settings in {}:",
            if zap { "zap" } else { "uninstall" },
            state::metadata_dir(paths, token)
                .join("config.json")
                .display()
        ));
    } else if zap {
        ui::ohai(&format!("Zapping Cask {token}"));
    } else {
        ui::ohai(&format!("Uninstalling Cask {token}"));
    }
    if zap
        && !list
            .iter()
            .any(|artifact| artifact.key == "zap" && !artifact.kwargs.is_empty())
    {
        ui::warn(&format!("No zap stanza present for Cask '{token}'"));
    }
    uninstall_phases(&env, &list, zap)?;
    if options.dry_run {
        return Ok(());
    }
    if zap {
        ui::ohai(&format!("Removing all staged versions of Cask '{token}'"));
        state::purge_all(paths, token)
    } else {
        if !version.is_empty() {
            ui::ohai(&format!(
                "Purging files for version {version} of Cask {token}"
            ));
            state::purge_version(paths, token, &version)?;
        }
        if options.force {
            state::purge_all(paths, token)?;
        }
        Ok(())
    }
}

pub use crate::outdated::Greedy;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutdatedCask {
    pub token: String,
    pub installed: String,
    pub current: String,
    /// The name to upgrade it by: `user/repo/token` for a tap cask.
    pub install_name: String,
}

/// Installed casks that are outdated, with brew's rules: disabled casks
/// never are; `version :latest` casks only with `--greedy`/`--greedy-latest`;
/// `auto_updates` casks as [`crate::outdated::auto_updates_outdated`] says;
/// others when the installed version differs from the API version. `tokens`
/// limits the check (named casks are greedy, as in brew).
pub fn outdated(
    config: &Config,
    index: &Index,
    tokens: Option<&[String]>,
    greedy: Greedy,
) -> Vec<OutdatedCask> {
    upgrade_candidates(config, index, tokens, greedy, None)
}

/// A real upgrade also collects casks whose apps have updated themselves.
/// Keep these out of the download queue, even when the app changes again.
pub fn upgrade_candidates(
    config: &Config,
    index: &Index,
    tokens: Option<&[String]>,
    greedy: Greedy,
    mut self_updates: Option<&mut Vec<OutdatedCask>>,
) -> Vec<OutdatedCask> {
    use crate::outdated::{self, AppStatus};
    let env_greedy = std::env::var_os("HOMEBREW_UPGRADE_GREEDY").is_some();
    let greedy_casks: Vec<String> = std::env::var("HOMEBREW_UPGRADE_GREEDY_CASKS")
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let mut out = Vec::new();
    for (token, installed) in state::installed_casks(&config.paths) {
        let named = tokens.is_some_and(|tokens| tokens.contains(&token));
        if tokens.is_some() && !named {
            continue;
        }
        // A tap can use the token, or an old token, of a homebrew/cask cask.
        let id = if state::third_party_tap(&config.paths, &token).is_some() {
            None
        } else {
            index
                .cask_id(&token)
                .or_else(|| index.cask_rename(&token).and_then(|new| index.cask_id(new)))
        };
        // A cask from a third-party tap: its receipt names the tap, and the
        // tap's Ruby file gives the current version.
        let (flags, current, install_name, tap_artifacts) = match id {
            Some(id) => (
                index.cask_flags(id),
                index.cask_version(id).to_owned(),
                token.clone(),
                Vec::new(),
            ),
            None => {
                let Some(tap) = state::read_receipt(&config.paths, &token).and_then(|receipt| {
                    receipt
                        .pointer("/source/tap")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                }) else {
                    continue;
                };
                if tap == "homebrew/cask" {
                    continue;
                }
                let full = format!("{tap}/{token}");
                let record = match crate::tap::load_cask_json(config, &full, true) {
                    Ok((_, bytes)) => serde_json::from_slice::<Value>(&bytes).unwrap_or_default(),
                    Err(error) => {
                        crate::ui::warn(&format!("cannot check {full} for an upgrade: {error:#}"));
                        continue;
                    }
                };
                let version = record
                    .get("version")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let mut flags = 0;
                if version == "latest" {
                    flags |= cask_flags::VERSION_LATEST;
                }
                if record.get("auto_updates").and_then(Value::as_bool) == Some(true) {
                    flags |= cask_flags::AUTO_UPDATES;
                }
                if crate::api::lifecycle(record.get("deprecate_args"), record.get("disable_args")).1
                {
                    flags |= cask_flags::DISABLED;
                }
                let raw_artifacts = record
                    .get("raw_artifacts")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                (flags, version, full, raw_artifacts)
            }
        };
        let greedy = Greedy {
            all: greedy.all || named || env_greedy || greedy_casks.contains(&token),
            ..greedy
        };
        let status = outdated::cask_candidate(flags, &installed, &current, greedy, |greedy_auto| {
            let raw_artifacts = match id {
                Some(id) => index
                    .cask_record(id)
                    .map(|record| record.raw_artifacts)
                    .unwrap_or_default(),
                None => tap_artifacts,
            };
            outdated::auto_updates_status(
                &raw_artifacts,
                &state::metadata_dir(&config.paths, &token),
                &installed,
                &current,
                greedy_auto,
                self_updates.is_some(),
            )
        });
        let candidate = OutdatedCask {
            token,
            installed,
            current,
            install_name,
        };
        if status == AppStatus::Outdated {
            out.push(candidate);
        } else if status == AppStatus::SelfUpdated
            && let Some(updates) = &mut self_updates
            && !state::is_pinned(&config.paths, &candidate.token)
        {
            updates.push(candidate);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config(root: &Path) -> Config {
        let platform = crate::config::Platform::detect();
        let paths = crate::config::Paths::resolve(&platform, |name| match name {
            "FERMENT_PREFIX" => Some(root.join("prefix")),
            "HOMEBREW_CACHE" => Some(root.join("cache")),
            _ => None,
        });
        Config { platform, paths }
    }

    #[cfg(target_os = "macos")]
    fn zip(dir: &Path, files: &[(&str, &[u8])]) -> PathBuf {
        let source = dir.join("zip-src");
        for (name, data) in files {
            let path = source.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, data).unwrap();
        }
        let archive = dir.join(format!("{}--tool.zip", "c".repeat(64)));
        assert!(
            std::process::Command::new("/usr/bin/ditto")
                .args(["-c", "-k"])
                .arg(&source)
                .arg(&archive)
                .status()
                .unwrap()
                .success()
        );
        archive
    }

    /// A full install, reinstall, upgrade and uninstall from a local zip,
    /// with the app dir and home inside a temporary directory.
    #[test]
    #[cfg(target_os = "macos")]
    fn install_upgrade_and_uninstall_from_a_local_archive() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let config = config(&root);
        let archive = zip(
            &root,
            &[
                ("Tool.app/Contents/Info.plist", b"<plist/>"),
                ("tool", b"#!/bin/sh\necho hi\n"),
            ],
        );
        let mut options = CaskOptions::default();
        options.explicit.insert(
            "appdir".into(),
            root.join("Applications")
                .to_string_lossy()
                .into_owned()
                .into(),
        );
        options.quarantine = false;
        let record = |version: &str| {
            serde_json::to_vec(&json!({
                "version": version, "sha256": ":no_check", "url_args": ["https://example.invalid/tool.zip"],
                "names": ["Tool"], "tap_string": "homebrew/cask",
                "raw_artifacts": [[":app", ["Tool.app"]], [":binary", ["tool"]], [":zap", {":trash": "~/.tool"}]],
            }))
            .unwrap()
        };
        let meta = Meta {
            homebrew_version: "7.0.21".into(),
            tap_git_head: None,
            source_path: root.join("api.json"),
        };
        let fetched = Fetched {
            path: archive.clone(),
            sha256: "x".into(),
            from_cache: true,
        };
        let prepared = Prepared::new(&config, "tool", &record("1.0"), &options).unwrap();
        install(
            &config,
            &prepared,
            &fetched,
            Action::Install,
            &options,
            &meta,
            true,
        )
        .unwrap();
        let paths = &config.paths;
        let app = root.join("Applications/Tool.app");
        assert!(app.join("Contents/Info.plist").is_file());
        assert_eq!(
            std::fs::read_link(paths.caskroom.join("tool/1.0/Tool.app")).unwrap(),
            app
        );
        assert_eq!(
            std::fs::read_link(paths.prefix.join("bin/tool")).unwrap(),
            paths.caskroom.join("tool/1.0/tool")
        );
        assert_eq!(
            state::installed_version(paths, "tool").as_deref(),
            Some("1.0")
        );
        let receipt = state::read_receipt(paths, "tool").unwrap();
        assert_eq!(
            receipt["uninstall_artifacts"],
            json!([{"app": ["Tool.app"]}, {"binary": ["tool"]}, {"zap": [{"trash": "~/.tool"}]}])
        );
        let saved = state::read_config(paths, "tool").unwrap();
        assert_eq!(saved.dir("appdir"), root.join("Applications"));

        // Reinstall without flags: the saved config keeps the scratch appdir.
        let reinstalled = Prepared::new(
            &config,
            "tool",
            &record("1.0"),
            &CaskOptions {
                quarantine: false,
                ..CaskOptions::default()
            },
        )
        .unwrap();
        assert_eq!(reinstalled.config.dir("appdir"), root.join("Applications"));
        install(
            &config,
            &reinstalled,
            &fetched,
            Action::Reinstall,
            &options,
            &meta,
            true,
        )
        .unwrap();
        assert!(app.is_dir());
        assert_eq!(
            state::installed_version(paths, "tool").as_deref(),
            Some("1.0")
        );
        assert!(!paths.caskroom.join("tool/1.0.upgrading").exists());

        let upgraded = Prepared::new(&config, "tool", &record("2.0"), &options).unwrap();
        install(
            &config,
            &upgraded,
            &fetched,
            Action::Upgrade,
            &options,
            &meta,
            true,
        )
        .unwrap();
        assert_eq!(
            state::installed_version(paths, "tool").as_deref(),
            Some("2.0")
        );
        assert!(!paths.caskroom.join("tool/1.0").exists());
        assert_eq!(
            std::fs::read_link(paths.prefix.join("bin/tool")).unwrap(),
            paths.caskroom.join("tool/2.0/tool")
        );

        // A failing upgrade (missing app in the archive) restores 2.0.
        let broken = serde_json::to_vec(&json!({
            "version": "3.0", "sha256": ":no_check", "url_args": ["https://example.invalid/tool.zip"],
            "raw_artifacts": [[":binary", ["tool"]], [":app", ["Missing.app"]]],
        }))
        .unwrap();
        let broken = Prepared::new(&config, "tool", &broken, &options).unwrap();
        let error = install(
            &config,
            &broken,
            &fetched,
            Action::Upgrade,
            &options,
            &meta,
            true,
        )
        .unwrap_err();
        assert!(error.to_string().contains("Missing.app"), "{error}");
        assert_eq!(
            state::installed_version(paths, "tool").as_deref(),
            Some("2.0")
        );
        assert!(app.is_dir());
        assert_eq!(
            std::fs::read_link(paths.prefix.join("bin/tool")).unwrap(),
            paths.caskroom.join("tool/2.0/tool")
        );
        assert!(!paths.caskroom.join("tool/3.0").exists());

        // An upgrade stopped after moving 2.0 aside (a crash): the next run
        // puts the backups back instead of calling the cask not installed.
        let metadata = state::metadata_dir(paths, "tool");
        for dir in [&paths.caskroom.join("tool"), &metadata] {
            std::fs::rename(dir.join("2.0"), dir.join("2.0.upgrading")).unwrap();
        }
        assert_eq!(state::installed_version(paths, "tool"), None);
        recover_backups(paths, "tool");
        assert_eq!(
            state::installed_version(paths, "tool").as_deref(),
            Some("2.0")
        );
        assert!(!paths.caskroom.join("tool/2.0.upgrading").exists());

        // Uninstall finds the app through the saved config, not the flags.
        let plain = CaskOptions {
            quarantine: false,
            ..CaskOptions::default()
        };
        uninstall(&config, "tool", &plain, false, None).unwrap();
        assert!(!app.exists());
        assert!(paths.prefix.join("bin/tool").symlink_metadata().is_err());
        assert!(!paths.caskroom.join("tool").exists());
        assert!(
            uninstall(&config, "tool", &plain, false, None)
                .unwrap_err()
                .to_string()
                .contains("is not installed")
        );
    }

    /// Flight blocks run from the cask's Ruby file: postflight during the
    /// install, uninstall_preflight during the uninstall, with the file kept
    /// in the Caskroom metadata in between.
    #[test]
    #[cfg(target_os = "macos")]
    fn flight_blocks_run_at_install_and_uninstall() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let config = config(&root);
        let archive = zip(&root, &[("tool", b"#!/bin/sh\necho hi\n")]);
        let options = CaskOptions {
            quarantine: false,
            ..Default::default()
        };
        let marker = root.join("marker");
        let record = serde_json::to_vec(&json!({
            "version": "1.0", "sha256": ":no_check", "url_args": ["https://example.invalid/tool.zip"],
            "names": ["Tool"], "tap_string": "homebrew/cask",
            "raw_artifacts": [[":binary", ["tool"]], [":postflight", ":empty_block"], [":uninstall_preflight", ":empty_block"]],
        }))
        .unwrap();
        let mut prepared = Prepared::new(&config, "tool", &record, &options).unwrap();
        assert!(prepared.has_ruby_blocks());
        prepared.ruby_source = Some(format!(
            r#"cask "tool" do
  version "1.0"
  sha256 :no_check
  url "https://example.invalid/tool.zip"
  binary "tool"
  postflight do
    File.write "{m}", "post #{{staged_path.basename}}"
  end
  uninstall_preflight do
    File.write "{m}", File.read("{m}") + " uninstall"
  end
end
"#,
            m = marker.display()
        ));
        let meta = Meta {
            homebrew_version: "7.0.21".into(),
            tap_git_head: None,
            source_path: root.join("api.json"),
        };
        let fetched = Fetched {
            path: archive,
            sha256: "x".into(),
            from_cache: true,
        };
        install(
            &config,
            &prepared,
            &fetched,
            Action::Install,
            &options,
            &meta,
            true,
        )
        .unwrap();
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "post 1.0");
        uninstall(&config, "tool", &options, false, None).unwrap();
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            "post 1.0 uninstall"
        );
    }

    #[test]
    fn outdated_rules() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let config = config(&root);
        for (token, version) in [
            ("plain", "1.0"),
            ("auto", "1.0"),
            ("latest", "latest"),
            ("same", "2.0"),
        ] {
            state::write_caskfile(&config.paths, token, version, &json!({})).unwrap();
        }
        let payload = json!({
            "formulae": {},
            "casks": {
                "plain": {"version": "1.1", "sha256": "a", "url_args": ["u"], "names": ["P"]},
                "auto": {"version": "1.1", "sha256": "a", "url_args": ["u"], "names": ["A"], "auto_updates": true},
                "latest": {"version": "latest", "sha256": ":no_check", "url_args": ["u"], "names": ["L"]},
                "same": {"version": "2.0", "sha256": "a", "url_args": ["u"], "names": ["S"]},
            },
        })
        .to_string();
        let built = crate::index::build(&payload, &config.platform, (0, 0)).unwrap();
        let file = root.join("index.bin");
        std::fs::write(&file, built).unwrap();
        let index = Index::open(&file).unwrap();
        let tokens = |greedy: Greedy| -> Vec<String> {
            outdated(&config, &index, None, greedy)
                .into_iter()
                .map(|cask| cask.token)
                .collect()
        };
        assert_eq!(tokens(Greedy::default()), ["plain"]);
        assert_eq!(
            tokens(Greedy {
                auto_updates: true,
                ..Greedy::default()
            }),
            ["auto", "plain"]
        );
        assert_eq!(
            tokens(Greedy {
                latest: true,
                ..Greedy::default()
            }),
            ["latest", "plain"]
        );
        assert_eq!(
            tokens(Greedy {
                all: true,
                ..Greedy::default()
            }),
            ["auto", "latest", "plain"]
        );
        let named = outdated(
            &config,
            &index,
            Some(&["auto".to_owned()]),
            Greedy::default(),
        );
        assert_eq!(
            named,
            [OutdatedCask {
                token: "auto".into(),
                installed: "1.0".into(),
                current: "1.1".into(),
                install_name: "auto".into(),
            }]
        );
    }
}
