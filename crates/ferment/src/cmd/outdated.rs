//! `outdated`: installed formulae and casks with a newer version in the index.

use super::Ctx;
use crate::args::Args;
use anyhow::{Result, bail};
use ferment_core::outdated::{self, Greedy, Outdated};
use ferment_core::query::installed::{self, InstalledCask, Rack};
use ferment_core::query::names::{self, Only, Package};
use ferment_core::query::term;
use std::io::Write as _;

fn json_entry(entry: &Outdated) -> serde_json::Value {
    serde_json::json!({
        "name": entry.name,
        "installed_versions": entry.installed_versions,
        "current_version": entry.current_version,
        "pinned": entry.pinned,
        "pinned_version": entry.pinned_version,
    })
}

pub fn outdated(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let bare_json = args.flag(&["--json"]);
    let json = args
        .value("--json")
        .or_else(|| bare_json.then(|| "v2".to_owned()));
    let only = Only::from_flags(
        args.flag(&["--formula", "--formulae"]),
        args.flag(&["--cask", "--casks"]),
    )
    .map_err(anyhow::Error::msg)?;
    let greedy_casks: Vec<String> = std::env::var("HOMEBREW_UPGRADE_GREEDY_CASKS")
        .unwrap_or_default()
        .split_whitespace()
        .map(str::to_owned)
        .collect();
    let greedy = Greedy {
        all: args.flag(&["--greedy", "-g"])
            || std::env::var_os("HOMEBREW_UPGRADE_GREEDY").is_some(),
        latest: args.flag(&["--greedy-latest"]),
        auto_updates: args.flag(&["--greedy-auto-updates"]),
    };
    args.flag(&["--fetch-HEAD"]);
    if args
        .value("--minimum-version")
        .or_else(|| args.value("--min-version"))
        .is_some()
    {
        bail!(
            "`fm outdated --minimum-version` is not supported yet. Run `fm outdated NAME` to compare against the newest version"
        );
    }
    let named = args.named()?;
    match json.as_deref() {
        None | Some("v2") => {}
        Some("v1") => bail!(
            "`fm outdated --json=v1` is no longer supported. Use `fm outdated --json=v2` instead."
        ),
        Some(other) => bail!("Invalid usage: invalid JSON version: {other}. Use `--json=v2`"),
    }
    let paths = ctx.config.paths.clone();
    let config = ctx.config.clone();
    let index = ctx.index()?;

    let mut racks: Vec<(Rack, u32)> = Vec::new();
    let mut casks: Vec<(InstalledCask, u32)> = Vec::new();
    if named.is_empty() {
        if only.formulae() {
            for rack in installed::racks(&paths) {
                if rack.tap().is_none()
                    && let Some(id) = index.formula_id(&rack.name)
                {
                    racks.push((rack, id));
                }
            }
        }
        if only.casks() {
            for cask in installed::casks(&paths) {
                if ferment_core::cask::state::third_party_tap(&paths, &cask.token).is_none()
                    && let Some(id) = index.cask_id(&cask.token)
                {
                    casks.push((cask, id));
                }
            }
        }
    } else {
        for name in &named {
            match names::resolve(index, &paths, name, only).map_err(anyhow::Error::msg)? {
                Package::Formula(id) => {
                    if let Some(rack) = installed::core_rack(&paths, index.formula_name(id)) {
                        racks.push((rack, id));
                    }
                }
                Package::Cask(id) => match InstalledCask::read(&paths, index.cask_token(id)) {
                    Some(cask) => casks.push((cask, id)),
                    None => bail!(
                        "Cask '{}' is not installed. Run `fm outdated` to check every installed package",
                        index.cask_token(id)
                    ),
                },
                Package::Installed { .. } => {}
            }
        }
    }

    let mut formulae: Vec<Outdated> = racks
        .iter()
        .filter_map(|(rack, id)| outdated::formula(index, rack, *id))
        .collect();
    // Tap formulae are not in the index; their tap's Ruby file has the version.
    if named.is_empty() && only.formulae() {
        for (full, installed, latest) in ferment_core::tap::outdated_formulae(&config) {
            let short = full.rsplit('/').next().unwrap_or(&full).to_owned();
            let pinned_version = ferment_core::cellar::pinned_version(&paths, &short);
            formulae.push(Outdated {
                name: full,
                installed_versions: vec![installed],
                current_version: latest,
                pinned: pinned_version.is_some(),
                pinned_version,
            });
        }
    }
    formulae.sort_by(|a, b| installed::short_name(&a.name).cmp(installed::short_name(&b.name)));
    let mut cask_entries: Vec<Outdated> = casks
        .iter()
        .filter_map(|(cask, id)| {
            let greedy = Greedy {
                all: greedy.all || greedy_casks.contains(&cask.token),
                ..greedy
            };
            outdated::cask(index, cask, *id, greedy)
        })
        .collect();
    // Casks from third-party taps are not in the index; the tap named in
    // their receipt has the current version.
    if named.is_empty() && only.casks() {
        let tap_casks = ferment_core::cask::installer::outdated(&config, index, None, greedy);
        for cask in tap_casks
            .into_iter()
            .filter(|cask| cask.install_name.contains('/'))
        {
            let pinned = ferment_core::cask::state::is_pinned(&paths, &cask.token);
            cask_entries.push(Outdated {
                name: cask.token,
                installed_versions: vec![cask.installed.clone()],
                current_version: cask.current,
                pinned,
                pinned_version: pinned.then_some(cask.installed),
            });
        }
    }
    let any = !formulae.is_empty() || !cask_entries.is_empty();
    let mut out = std::io::stdout().lock();
    if json.is_some() {
        let document = serde_json::json!({
            "formulae": formulae.iter().map(json_entry).collect::<Vec<_>>(),
            "casks": cask_entries.iter().map(json_entry).collect::<Vec<_>>(),
        });
        writeln!(out, "{}", serde_json::to_string_pretty(&document)?)?;
    } else {
        let verbose = (term::stdout_is_tty() || ctx.verbose) && !ctx.quiet;
        for entry in &formulae {
            if verbose {
                let pinned = entry
                    .pinned_version
                    .as_ref()
                    .map(|version| format!(" [pinned at {version}]"))
                    .unwrap_or_default();
                writeln!(
                    out,
                    "{} ({}) < {}{pinned}",
                    entry.name,
                    entry.installed_versions.join(", "),
                    entry.current_version
                )?;
            } else {
                writeln!(out, "{}", entry.name)?;
            }
        }
        for entry in &cask_entries {
            if verbose {
                let pinned = entry
                    .pinned_version
                    .as_ref()
                    .map(|version| format!(" [pinned at {version}]"))
                    .unwrap_or_default();
                let installed = entry.installed_versions.join(", ");
                if installed == "latest" && entry.current_version == "latest" {
                    writeln!(
                        out,
                        "{} (latest) [checksum checked on upgrade]{pinned}",
                        entry.name
                    )?;
                } else {
                    writeln!(
                        out,
                        "{} ({installed}) != {}{pinned}",
                        entry.name, entry.current_version
                    )?;
                }
            } else {
                writeln!(out, "{}", entry.name)?;
            }
        }
    }
    Ok(u8::from(!named.is_empty() && any))
}
