//! `link`, `unlink`, `pin` and `unpin`.

use super::Ctx;
use crate::args::Args;
use anyhow::{Result, anyhow, bail};
use ferment_core::cellar::{self, Keg};
use ferment_core::link::{self, LinkOptions};
use ferment_core::ui;

/// The keg a formula name refers to, resolving aliases through the index.
fn keg_for(ctx: &mut Ctx, name: &str) -> Result<Keg> {
    let paths = ctx.config.paths.clone();
    if let Some(keg) = cellar::current_keg(&paths, name) {
        return Ok(keg);
    }
    let canonical = ctx.index().ok().and_then(|index| {
        index
            .resolve_formula(name)
            .map(|id| index.formula_name(id).to_owned())
    });
    canonical
        .and_then(|canonical| cellar::current_keg(&paths, &canonical))
        .ok_or_else(|| anyhow!("No such keg: {}", paths.cellar.join(name).display()))
}

pub fn link(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let overwrite = args.flag(&["--overwrite"]);
    let dry_run = args.flag(&["--dry-run", "-n"]);
    let force = args.flag(&["--force", "-f"]);
    args.flag(&["--HEAD"]);
    let names = args.named()?;
    if names.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 installed formula argument.\nExample: fm link wget"
        );
    }
    let paths = ctx.config.paths.clone();
    for name in names {
        let keg = keg_for(ctx, &name)?;
        if cellar::linked_version(&paths, &keg.name).as_deref() == Some(keg.version.as_str())
            && !dry_run
        {
            ui::warn(&format!(
                "Already linked: {}\nTo relink, run:\n  fm unlink {} && fm link {}",
                keg.path.display(),
                keg.name,
                keg.name
            ));
            continue;
        }
        let record = ctx.index().ok().and_then(|index| {
            index
                .resolve_formula(&keg.name)
                .and_then(|id| index.formula_record(id).ok())
        });
        let keg_only = record
            .as_ref()
            .is_some_and(|record| record.is_keg_only_on(&ctx.config.platform));
        if keg_only && !force {
            ui::warn(&format!(
                "{} is keg-only and must be linked with `--force`.",
                keg.name
            ));
            continue;
        }
        if dry_run {
            let report = link::link(
                &paths,
                &keg,
                LinkOptions {
                    overwrite,
                    dry_run: true,
                },
            )?;
            if overwrite {
                ui::say(format_args!("Would remove:"));
            } else {
                ui::say(format_args!("Would link:"));
            }
            for line in report.listed {
                ui::say(format_args!("{line}"));
            }
            continue;
        }
        link::optlink(&paths, &keg, &[])?;
        let shown = std::fs::canonicalize(&keg.path).unwrap_or(keg.path.clone());
        ui::put(format_args!("Linking {}... ", shown.display()));
        let report = link::link(
            &paths,
            &keg,
            LinkOptions {
                overwrite,
                dry_run: false,
            },
        )?;
        ui::say(format_args!("{} symlinks created.", report.created));
    }
    Ok(0)
}

pub fn unlink(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let dry_run = args.flag(&["--dry-run", "-n"]);
    let names = args.named()?;
    if names.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 installed formula argument.\nExample: fm unlink wget"
        );
    }
    let paths = ctx.config.paths.clone();
    for name in names {
        let kegs = {
            let keg = keg_for(ctx, &name)?;
            cellar::kegs(&paths, &keg.name)
        };
        for keg in kegs {
            if dry_run {
                ui::say(format_args!("Would remove:"));
                link::unlink(&paths, &keg, true)?;
                continue;
            }
            let shown = std::fs::canonicalize(&keg.path).unwrap_or(keg.path.clone());
            let removed = link::unlink(&paths, &keg, false)?;
            if removed > 0 || cellar::linked_version(&paths, &keg.name).is_none() {
                ui::say(format_args!(
                    "Unlinking {}... {removed} symlinks removed.",
                    shown.display()
                ));
            }
        }
    }
    Ok(0)
}

pub fn pin(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    args.flag(&["--formula", "--formulae"]);
    let names = args.named()?;
    if names.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 installed formula argument.\nExample: fm pin wget"
        );
    }
    let paths = ctx.config.paths.clone();
    for name in names {
        let keg = keg_for(ctx, &name)?;
        if cellar::pinned_version(&paths, &keg.name).is_some() {
            ui::warn(&format!("{} already pinned", keg.name));
            continue;
        }
        // brew pins the newest installed keg.
        let newest = cellar::kegs(&paths, &keg.name).pop().unwrap_or(keg);
        link::pin(&paths, &newest)?;
        if let Some(warning) = pinned_sibling_warning(ctx, &newest) {
            ui::warn(&warning);
        }
    }
    Ok(0)
}

/// brew's `Caveats#pinned_sibling_text`: the shell runs the commands of a
/// linked sibling (`php` for `php@8.5`) instead of the pinned formula's, so
/// the pin does not hold what the user runs.
fn pinned_sibling_warning(ctx: &mut Ctx, keg: &Keg) -> Option<String> {
    if std::env::var_os("HOMEBREW_NO_PATH_SHADOW_CHECK").is_some_and(|value| !value.is_empty()) {
        return None;
    }
    let paths = ctx.config.paths.clone();
    let cellar_dir = std::fs::canonicalize(&paths.cellar).ok()?;
    let path = std::env::var_os("PATH")?;
    let family = |name: &str| name.split('@').next().unwrap_or(name).to_owned();
    // Where the shell finds each command, and the sibling keg it belongs to.
    let mut found = Vec::new();
    for dir in ["bin", "sbin"].map(|dir| paths.opt().join(&keg.name).join(dir)) {
        for command in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let Some(first) = std::env::split_paths(&path)
                .map(|dir| dir.join(command.file_name()))
                .find(|candidate| candidate.is_file())
            else {
                continue;
            };
            let Ok(target) = std::fs::canonicalize(&first) else {
                continue;
            };
            let mut parts = target
                .strip_prefix(&cellar_dir)
                .into_iter()
                .flat_map(|rest| rest.iter())
                .map(|part| part.to_string_lossy().into_owned());
            if let (Some(name), Some(version)) = (parts.next(), parts.next())
                && name != keg.name
                && family(&name) == family(&keg.name)
            {
                found.push((first, name, version));
            }
        }
    }
    let (_, sibling, version) = found.iter().find(|(_, name, version)| {
        cellar::linked_version(&paths, name).as_deref() == Some(version.as_str())
    })?;
    let name = &keg.name;
    let record = ctx.index().ok().and_then(|index| {
        let id = index.resolve_formula(name)?;
        index.formula_record(id).ok()
    });
    let keg_only = record
        .as_ref()
        .is_some_and(|record| record.is_keg_only_on(&ctx.config.platform));
    let versioned = record
        .and_then(|record| record.keg_only_args)
        .is_some_and(|args| {
            args.first().and_then(serde_json::Value::as_str) == Some(":versioned_formula")
        });
    let mut advice = vec![format!("remove the pin, run:\n  fm unpin {name}")];
    // `fm link` does not move commands found in a sibling's `opt` directory,
    // and refuses other keg-only formulae without `--force`.
    let in_prefix = |file: &std::path::Path| {
        ["bin", "sbin"]
            .iter()
            .any(|dir| file.parent() == Some(&paths.prefix.join(dir)))
    };
    if found.iter().all(|(file, _, _)| in_prefix(file)) && (!keg_only || versioned) {
        let link = format!("switch to {name}, run:\n  fm link {name}");
        // An unlinked formula should be linked, unless it is keg-only.
        advice.insert(usize::from(keg_only), link);
    }
    Some(format!(
        "{name} is pinned, but {sibling} ({version}) is the linked version.\nTo {}",
        advice.join("\nOr to ")
    ))
}

pub fn unpin(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    args.flag(&["--formula", "--formulae"]);
    let names = args.named()?;
    if names.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 installed formula argument.\nExample: fm unpin wget"
        );
    }
    let paths = ctx.config.paths.clone();
    for name in names {
        let keg = keg_for(ctx, &name)?;
        if cellar::pinned_version(&paths, &keg.name).is_none() {
            ui::warn(&format!("{} not pinned", keg.name));
            continue;
        }
        link::unpin(&paths, &keg.name)?;
    }
    Ok(0)
}
