//! `update`, `update-if-needed` and `cleanup`.

use super::Ctx;
use crate::args::Args;
use anyhow::Result;
use ferment_core::cellar::{self, Keg};
use ferment_core::store::{self, UpdateOutcome};
use ferment_core::{install, ui};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub fn update(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let force = args.flag(&["--force", "-f"]);
    args.flag(&["--auto-update", "--merge"]);
    args.named()?;
    let previous = ctx.index().ok().map(|index| {
        (0..index.formula_count())
            .map(|id| {
                (
                    index.formula_name(id).to_owned(),
                    index.formula_pkg_version(id),
                )
            })
            .collect::<std::collections::HashMap<_, _>>()
    });
    // Taps are git repositories; pull them while the package list downloads.
    let tap_paths = ctx.config.paths.clone();
    let taps = std::thread::spawn(move || ferment_core::tap::update_all(&tap_paths));
    let runtime = ferment_core::runtime()?;
    let version_cache = super::self_update::version_cache(ctx);
    let (outcome, ()) = runtime.block_on(async {
        tokio::join!(
            store::update(&ctx.config, force),
            super::self_update::refresh_version_cache(version_cache)
        )
    });
    let outcome = outcome?;
    drop(runtime);
    ctx.reload_index();
    let (changed_taps, tap_errors) = taps.join().unwrap_or_default();
    for error in tap_errors {
        ui::warn(&format!("could not update the tap {error}"));
    }
    if !changed_taps.is_empty() {
        ui::say(format_args!(
            "Updated {} tap{} ({}).",
            changed_taps.len(),
            if changed_taps.len() == 1 { "" } else { "s" },
            changed_taps.join(", ")
        ));
    }
    match outcome {
        UpdateOutcome::Unchanged => ui::say(format_args!("Already up-to-date.")),
        UpdateOutcome::Updated => {
            let config = ctx.config.clone();
            let index = ctx.index()?;
            let mut outdated = Vec::new();
            if let Some(previous) = previous {
                for name in cellar::installed_formulae(&config.paths) {
                    let Some(id) = index.formula_id(&name) else {
                        continue;
                    };
                    if previous
                        .get(&name)
                        .is_some_and(|old| *old != index.formula_pkg_version(id))
                    {
                        outdated.push(name);
                    }
                }
            }
            ui::say(format_args!(
                "Updated 2 taps (homebrew/core and homebrew/cask)."
            ));
            if !outdated.is_empty() {
                ui::ohai("Outdated Formulae");
                for name in outdated {
                    ui::say(format_args!("{name}"));
                }
                ui::say(format_args!(
                    "\nYou have outdated formulae installed.\nYou can upgrade them with fm upgrade\nor list them with fm outdated."
                ));
            }
        }
    }
    if let Some(notice) = super::self_update::update_notice(ctx) {
        ui::ohai(&notice);
    }
    Ok(0)
}

pub fn update_if_needed(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    args.named()?;
    store::auto_update(&ctx.config);
    Ok(0)
}

struct Cleaner {
    dry_run: bool,
    freed: u64,
}

impl Cleaner {
    fn remove(&mut self, path: &Path) {
        let is_dir = std::fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir());
        let (files, bytes) = if is_dir {
            cellar::disk_usage(path)
        } else {
            (
                1,
                std::fs::symlink_metadata(path).map_or(0, |meta| meta.len()),
            )
        };
        let detail = if is_dir {
            format!(" ({files} files, {})", cellar::disk_size(bytes))
        } else {
            format!(" ({})", cellar::disk_size(bytes))
        };
        if self.dry_run {
            ui::say(format_args!("Would remove: {}{detail}", path.display()));
        } else {
            ui::say(format_args!("Removing: {}...{detail}", path.display()));
            let result = if is_dir {
                install::make_writable_and_remove(path)
            } else {
                std::fs::remove_file(path)
            };
            if let Err(error) = result {
                ui::warn(&format!("could not remove {}: {error}", path.display()));
                return;
            }
        }
        self.freed += bytes;
    }
}

/// Old kegs of `name` that brew's cleanup would remove: every keg except
/// the newest, the linked one and the pinned one.
fn old_kegs(ctx: &Ctx, name: &str) -> Vec<Keg> {
    let paths = &ctx.config.paths;
    let mut kegs = cellar::kegs(paths, name);
    if kegs.len() < 2 {
        return Vec::new();
    }
    kegs.pop();
    let linked = cellar::linked_version(paths, name);
    let pinned = cellar::pinned_version(paths, name);
    kegs.retain(|keg| {
        if linked.as_deref() == Some(keg.version.as_str()) {
            ui::warn(&format!(
                "Skipping (old) {} due to it being linked",
                keg.path.display()
            ));
            return false;
        }
        if pinned.as_deref() == Some(keg.version.as_str()) {
            ui::warn(&format!(
                "Skipping (old) {} due to it being pinned",
                keg.path.display()
            ));
            return false;
        }
        true
    });
    kegs
}

/// Cached downloads that are stale: `<sha>--<name>--<version>...` where the
/// version is not the installed one, or anything older than `max_age`.
fn stale_downloads(ctx: &Ctx, only: Option<&[String]>, max_age: Option<Duration>) -> Vec<PathBuf> {
    let paths = &ctx.config.paths;
    let Ok(entries) = std::fs::read_dir(paths.downloads()) else {
        return Vec::new();
    };
    let now = SystemTime::now();
    let mut stale = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if file_name.ends_with(".incomplete") {
            if !ferment_core::partial::Partial::in_use(&ctx.config, &path) {
                stale.push(path);
            }
            continue;
        }
        let old = max_age.is_some_and(|max_age| {
            entry
                .metadata()
                .and_then(|meta| meta.modified())
                .is_ok_and(|modified| now.duration_since(modified).is_ok_and(|age| age > max_age))
        });
        // `<hash>--<name>--<pkg_version>.<tag>.bottle...`
        let Some((_, rest)) = file_name.split_once("--") else {
            continue;
        };
        let Some((name, version_part)) = rest.split_once("--") else {
            if old && only.is_none() {
                stale.push(path);
            }
            continue;
        };
        if only.is_some_and(|names| !names.iter().any(|candidate| candidate == name)) {
            continue;
        }
        let installed = cellar::kegs(paths, name);
        let is_installed_version = installed
            .iter()
            .any(|keg| version_part.starts_with(&format!("{}.", keg.version)));
        if old || (!installed.is_empty() && !is_installed_version) {
            stale.push(path);
        }
    }
    stale
}

pub fn cleanup(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let dry_run = args.flag(&["--dry-run", "-n"]);
    let scrub = args.flag(&["--scrub", "-s"]);
    let prune = args.value("--prune");
    args.flag(&["--prune-prefix"]);
    let names = args.named()?;
    let mut cleaner = Cleaner { dry_run, freed: 0 };
    let paths = ctx.config.paths.clone();
    let formulae = if names.is_empty() {
        cellar::installed_formulae(&paths)
    } else {
        names.clone()
    };
    for name in &formulae {
        for keg in old_kegs(ctx, name) {
            if !dry_run {
                let _ = ferment_core::link::unlink(&paths, &keg, false);
            }
            cleaner.remove(&keg.path);
        }
    }
    let max_age = match prune.as_deref() {
        Some("all") => Some(Duration::ZERO),
        Some(days) => days
            .parse::<u64>()
            .ok()
            .map(|days| Duration::from_secs(days * 86_400)),
        None if scrub => Some(Duration::ZERO),
        None => {
            let days = std::env::var("HOMEBREW_CLEANUP_MAX_AGE_DAYS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(120u64);
            Some(Duration::from_secs(days * 86_400))
        }
    };
    let only = (!names.is_empty()).then_some(names.as_slice());
    for path in stale_downloads(ctx, only, max_age) {
        cleaner.remove(&path);
    }
    if names.is_empty()
        && let Some(max_age) = max_age
    {
        for path in ferment_core::keg_store::stale(&ctx.config, max_age) {
            cleaner.remove(&path);
        }
    }
    if names.is_empty() {
        // Dangling convenience symlinks in the cache root.
        if let Ok(entries) = std::fs::read_dir(&paths.cache) {
            for entry in entries.flatten() {
                let path = entry.path();
                if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink())
                    && !path.exists()
                {
                    if dry_run {
                        ui::say(format_args!("Would remove: {}", path.display()));
                    } else {
                        let _ = std::fs::remove_file(&path);
                    }
                }
            }
        }
        // Staging directories left by an interrupted install.
        for path in install::stale_staging(&paths) {
            cleaner.remove(&path);
        }
        if !dry_run {
            let _ = std::fs::write(paths.cache.join(".cleaned"), b"");
        }
    }
    if cleaner.freed > 0 {
        let size = cellar::disk_size(cleaner.freed);
        if dry_run {
            ui::ohai(&format!(
                "This operation would free approximately {size} of disk space."
            ));
        } else {
            ui::ohai(&format!(
                "This operation has freed approximately {size} of disk space."
            ));
        }
    }
    Ok(0)
}
