//! `bundle`: install, check, list, dump and clean up a Brewfile.
//!
//! The Brewfile is Ruby; `ferment-rb` evaluates it. All missing formulae are
//! installed as one plan, so their bottles download and pour in parallel.

use super::Ctx;
use crate::args::Args;
use anyhow::{Context as _, Result, bail};
use ferment_core::cellar;
use ferment_core::install::{InstallOptions, Mode};
use ferment_core::ui;
use ferment_rb::BrewfileEntry;
use std::path::{Path, PathBuf};

fn brewfile_path(args: &mut Args, global: bool) -> PathBuf {
    if let Some(file) = args.value("--file") {
        return PathBuf::from(file);
    }
    if global {
        if let Some(file) = std::env::var_os("HOMEBREW_BUNDLE_FILE_GLOBAL") {
            return PathBuf::from(file);
        }
        let home = PathBuf::from(std::env::var_os("HOME").unwrap_or_default());
        let xdg =
            std::env::var_os("XDG_CONFIG_HOME").map_or_else(|| home.join(".config"), PathBuf::from);
        for candidate in [
            xdg.join("homebrew/Brewfile"),
            home.join(".homebrew/Brewfile"),
        ] {
            if candidate.exists() {
                return candidate;
            }
        }
        return home.join(".Brewfile");
    }
    std::env::var_os("HOMEBREW_BUNDLE_FILE")
        .map_or_else(|| PathBuf::from("Brewfile"), PathBuf::from)
}

fn load(ctx: &Ctx, path: &Path) -> Result<Vec<BrewfileEntry>> {
    let source = if path.as_os_str() == "-" {
        let mut text = String::new();
        std::io::Read::read_to_string(&mut std::io::stdin(), &mut text)?;
        text
    } else {
        std::fs::read_to_string(path).with_context(|| {
            format!(
                "read the Brewfile {}. Create one with `fm bundle dump`, or pass --file=<path>",
                path.display()
            )
        })?
    };
    ferment_rb::load_brewfile(&source, &ferment_core::tap::host(&ctx.config))
        .map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))
}

/// Short formula name (`user/repo/x` → `x`) for Cellar lookups.
fn short(name: &str) -> &str {
    name.rsplit('/').next().unwrap_or(name)
}

fn is_installed_formula(ctx: &Ctx, name: &str) -> bool {
    !cellar::kegs(&ctx.config.paths, short(name)).is_empty()
}

fn is_installed_cask(ctx: &Ctx, token: &str) -> bool {
    ctx.config.paths.caskroom.join(short(token)).is_dir()
}

/// The formula that installs a Brewfile entry which is not a formula or cask.
fn package_manager(entry: &BrewfileEntry) -> Option<&str> {
    match entry {
        BrewfileEntry::Mas { .. } => Some("mas"),
        BrewfileEntry::Other { kind, .. } => Some(match kind.as_str() {
            "cargo" => "rust",
            "npm" => "node",
            other => other,
        }),
        _ => None,
    }
}

/// Run a bundle extension installer (`mas`, `code`, `cargo`, ...).
fn run_external(program: &str, args: &[&str]) -> bool {
    std::process::Command::new(program)
        .args(args)
        .status()
        .is_ok_and(|status| status.success())
}

pub fn bundle(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let global = args.flag(&["--global", "-g"]);
    let no_upgrade =
        args.flag(&["--no-upgrade"]) || std::env::var_os("HOMEBREW_BUNDLE_NO_UPGRADE").is_some();
    let force = args.flag(&["--force", "-f"]);
    let verbose = ctx.verbose;
    let describe = !args.flag(&["--no-describe"]);
    args.flag(&[
        "--describe",
        "--no-lock",
        "--all",
        "--formula",
        "--brews",
        "--cask",
        "--casks",
        "--tap",
        "--taps",
        "--mas",
        "--vscode",
        "--zap",
        "--cleanup",
        "--install",
        "--quiet",
    ]);
    let path = brewfile_path(args, global);
    let named = args.named()?;
    let subcommand = named.first().map(String::as_str).unwrap_or("install");
    match subcommand {
        "install" | "upgrade" => install(ctx, &path, no_upgrade && subcommand == "install"),
        "check" => check(ctx, &path, no_upgrade, verbose),
        "list" => {
            for entry in load(ctx, &path)? {
                match entry {
                    BrewfileEntry::Brew { name, .. } => ui::say(format_args!("{name}")),
                    BrewfileEntry::Cask { token, .. } => ui::say(format_args!("{token}")),
                    _ => {}
                }
            }
            Ok(0)
        }
        "dump" => dump(ctx, &path, force, describe),
        "cleanup" => cleanup(ctx, &path, force),
        other => bail!(
            "Invalid usage: unknown fm bundle subcommand `{other}`.\nUse one of: install, upgrade, check, list, dump, cleanup"
        ),
    }
}

fn install(ctx: &mut Ctx, path: &Path, no_upgrade: bool) -> Result<u8> {
    let entries = load(ctx, path)?;
    let outdated: Vec<String> = if no_upgrade {
        Vec::new()
    } else {
        let racks = ferment_core::query::installed::racks(&ctx.config.paths);
        ferment_core::install::outdated_names(&racks, ctx.index()?)
    };
    // brew applies `trusted: true` before anything loads the entries.
    let paths = ctx.config.paths.clone();
    for entry in &entries {
        let (kind, name, options) = match entry {
            BrewfileEntry::Tap { name, options, .. } => {
                (ferment_core::trust::Kind::Tap, name, options)
            }
            BrewfileEntry::Brew { name, options } => {
                (ferment_core::trust::Kind::Formula, name, options)
            }
            BrewfileEntry::Cask { token, options } => {
                (ferment_core::trust::Kind::Cask, token, options)
            }
            _ => continue,
        };
        if options.get("trusted").and_then(serde_json::Value::as_bool) != Some(true) {
            continue;
        }
        let full = options
            .get("full_name")
            .and_then(serde_json::Value::as_str)
            .unwrap_or(name);
        let entry = if kind == ferment_core::trust::Kind::Tap {
            let tap = ferment_core::tap::TapName::parse(full)
                .with_context(|| format!("Invalid tap name in Brewfile: {full}"))?;
            ferment_core::trust::tap_reference(&paths, &tap)
        } else if let Some((tap, item)) = ferment_core::tap::split_full_name(full) {
            ferment_core::trust::item_entry(&paths, &tap, &item)
        } else {
            // Only fully-qualified names map to a tap.
            continue;
        };
        ferment_core::trust::update(kind, &entry, true)?;
    }
    let mut formulae = Vec::new();
    let mut casks = Vec::new();
    let mut failures = 0u8;
    let mut count = 0usize;
    for entry in &entries {
        match entry {
            BrewfileEntry::Tap { name, url, .. } => {
                let tap = ferment_core::tap::TapName::parse(name)
                    .with_context(|| format!("Invalid tap name in Brewfile: {name}"))?;
                if ferment_core::tap::tap(&ctx.config.paths, &tap, url.as_deref(), true)? {
                    ui::say(format_args!("Tapping {name}"));
                } else {
                    ui::say(format_args!("Using {name}"));
                }
                count += 1;
            }
            BrewfileEntry::Brew { name, .. } => {
                if is_installed_formula(ctx, name) {
                    if outdated.iter().any(|candidate| candidate == short(name)) {
                        ui::say(format_args!("Upgrading {name}"));
                        formulae.push(name.clone());
                    } else {
                        ui::say(format_args!("Using {name}"));
                    }
                } else {
                    ui::say(format_args!("Installing {name}"));
                    formulae.push(name.clone());
                }
                count += 1;
            }
            BrewfileEntry::Cask { token, options } => {
                if is_installed_cask(ctx, token) {
                    ui::say(format_args!("Using {token}"));
                } else {
                    ui::say(format_args!("Installing {token}"));
                    // `user/repo/token` keeps a tap cask in its tap.
                    let full = options
                        .get("full_name")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or(token);
                    casks.push(full.to_owned());
                }
                count += 1;
            }
            BrewfileEntry::Mas { name, id } => {
                ui::say(format_args!("Installing {name}"));
                if !run_external("mas", &["install", &id.to_string()]) {
                    ui::error(&format!(
                        "Installing {name} has failed! Install `mas` (fm install mas) and sign in to the App Store"
                    ));
                    failures = 1;
                }
                count += 1;
            }
            BrewfileEntry::Vscode { id } => {
                ui::say(format_args!("Installing {id}"));
                if !run_external("code", &["--install-extension", id, "--force"]) {
                    ui::error(&format!(
                        "Installing {id} has failed! Is the `code` command on PATH?"
                    ));
                    failures = 1;
                }
                count += 1;
            }
            BrewfileEntry::Other { kind, name, .. } => {
                let ok = match kind.as_str() {
                    "cargo" => run_external("cargo", &["install", name]),
                    "go" => run_external("go", &["install", &format!("{name}@latest")]),
                    "uv" => run_external("uv", &["tool", "install", name]),
                    "npm" => run_external("npm", &["install", "--global", name]),
                    "flatpak" => run_external("flatpak", &["install", "--noninteractive", name]),
                    _ => {
                        ui::warn(&format!(
                            "Skipping {kind} \"{name}\": ferment does not manage {kind} packages"
                        ));
                        true
                    }
                };
                if !ok {
                    ui::error(&format!("Installing {kind} {name} has failed!"));
                    failures = 1;
                }
                count += 1;
            }
        }
    }
    let options = InstallOptions {
        quiet: true,
        ..InstallOptions::default()
    };
    // Installed ones are upgraded only when outdated: the plan skips current kegs.
    failures |= super::install::run(
        ctx,
        (&formulae, Mode::Upgrade),
        (&casks, Mode::Install),
        &options,
        super::cask::env_options()?,
    )?;
    // `autoremove` must not take what the Brewfile asks for, or the package
    // managers its other entries need, when their dependents go.
    for name in entries.iter().filter_map(|entry| match entry {
        BrewfileEntry::Brew { name, .. } => Some(short(name)),
        other => package_manager(other),
    }) {
        for keg in cellar::kegs(&ctx.config.paths, name) {
            if keg.receipt().is_some_and(|receipt| !receipt.on_request()) {
                cellar::Receipt::set_on_request(&keg.receipt_path(), true)?;
            }
        }
    }
    if failures != 0 {
        bail!("`fm bundle` failed! Fix the errors above and run it again");
    }
    ui::say(format_args!(
        "`fm bundle` complete. {count} Brewfile dependencies now installed."
    ));
    Ok(0)
}

fn check(ctx: &mut Ctx, path: &Path, no_upgrade: bool, verbose: bool) -> Result<u8> {
    let entries = load(ctx, path)?;
    let outdated: Vec<String> = if no_upgrade {
        Vec::new()
    } else {
        let racks = ferment_core::query::installed::racks(&ctx.config.paths);
        ferment_core::install::outdated_names(&racks, ctx.index()?)
    };
    let mut missing = Vec::new();
    for entry in &entries {
        match entry {
            BrewfileEntry::Brew { name, .. }
                if !is_installed_formula(ctx, name)
                    || outdated.iter().any(|o| o == short(name)) =>
            {
                missing.push(format!("Formula {name} needs to be installed or updated."));
            }
            BrewfileEntry::Cask { token, .. } if !is_installed_cask(ctx, token) => {
                missing.push(format!("Cask {token} needs to be installed or updated."));
            }
            BrewfileEntry::Tap { name, .. } => {
                let installed = ferment_core::tap::TapName::parse(name)
                    .is_some_and(|tap| tap.path(&ctx.config.paths).is_dir());
                if !installed {
                    missing.push(format!("Tap {name} needs to be tapped."));
                }
            }
            _ => {}
        }
    }
    if missing.is_empty() {
        ui::say(format_args!("The Brewfile's dependencies are satisfied."));
        return Ok(0);
    }
    eprintln!("fm bundle can't satisfy your Brewfile's dependencies.");
    if verbose {
        for line in &missing {
            eprintln!("→ {line}");
        }
    } else {
        eprintln!("Run `fm bundle check --verbose` to list unmet dependencies.");
    }
    eprintln!("Satisfy missing dependencies with `fm bundle install`.");
    Ok(1)
}

fn dump(ctx: &mut Ctx, path: &Path, force: bool, describe: bool) -> Result<u8> {
    if path.as_os_str() != "-" && path.exists() && !force {
        bail!(
            "{} already exists.\nUse `fm bundle dump --force` to overwrite it",
            path.display()
        );
    }
    let paths = ctx.config.paths.clone();
    let mut out = String::new();
    for tap in ferment_core::tap::installed_taps(&paths) {
        out.push_str(&format!("tap \"{}\"\n", tap.full()));
    }
    // Formulae installed on request ("leaves" in brew's dump sense).
    for rack in ferment_core::query::installed::racks(&paths) {
        let (name, receipt) = (&rack.name, rack.receipt());
        if receipt
            .as_ref()
            .is_some_and(|receipt| !receipt.on_request())
        {
            continue;
        }
        let tap = receipt
            .as_ref()
            .and_then(|receipt| receipt.tap().map(str::to_owned));
        let full = match tap.as_deref() {
            Some(tap) if tap != "homebrew/core" => format!("{tap}/{name}"),
            _ => name.clone(),
        };
        if describe
            && let Ok(index) = ctx.index()
            && let Some(id) = index.formula_id(name)
            && !index.formula_desc(id).is_empty()
        {
            out.push_str(&format!("# {}\n", index.formula_desc(id)));
        }
        out.push_str(&format!("brew \"{full}\"\n"));
    }
    for token in cellar::installed_casks(&paths) {
        if describe
            && let Ok(index) = ctx.index()
            && let Some(id) = index.cask_id(&token)
            && !index.cask_desc(id).is_empty()
        {
            out.push_str(&format!("# {}\n", index.cask_desc(id)));
        }
        out.push_str(&format!("cask \"{token}\"\n"));
    }
    if path.as_os_str() == "-" {
        ui::put(format_args!("{out}"));
    } else {
        ferment_core::store::write_atomic(path, out.as_bytes())?;
    }
    Ok(0)
}

fn cleanup(ctx: &mut Ctx, path: &Path, force: bool) -> Result<u8> {
    let entries = load(ctx, path)?;
    let config = ctx.config.clone();
    let paths = config.paths.clone();
    // The Brewfile's casks and, through them, every cask and formula they need.
    let mut wanted_casks: Vec<String> = Vec::new();
    let mut cask_formulae: Vec<String> = Vec::new();
    let mut waiting: Vec<String> = entries
        .iter()
        .filter_map(|entry| match entry {
            BrewfileEntry::Cask { token, .. } => Some(short(token).to_owned()),
            _ => None,
        })
        .collect();
    while let Some(name) = waiting.pop() {
        let Some(token) = super::cask::installed_token(ctx, &name)? else {
            continue;
        };
        if wanted_casks.contains(&token) {
            continue;
        }
        let index = ctx.index().ok();
        waiting.extend(super::cask::dependencies(&config, index, &token, "cask"));
        cask_formulae.extend(
            super::cask::dependencies(&config, index, &token, "formula")
                .iter()
                .map(|name| short(name).to_owned()),
        );
        wanted_casks.push(token);
    }
    let wanted_formulae: Vec<String> = entries
        .iter()
        .filter_map(|entry| match entry {
            BrewfileEntry::Brew { name, .. } => Some(short(name)),
            other => package_manager(other),
        })
        .map(str::to_owned)
        .chain(cask_formulae)
        .collect();
    // Keep the runtime dependencies of wanted formulae.
    let mut keep: std::collections::HashSet<String> = wanted_formulae.iter().cloned().collect();
    for name in &wanted_formulae {
        if let Some(receipt) = cellar::current_keg(&paths, name).and_then(|keg| keg.receipt())
            && let Some(deps) = receipt.runtime_dependency_racks()
        {
            keep.extend(deps);
        }
    }
    let extra_formulae: Vec<String> = cellar::installed_formulae(&paths)
        .into_iter()
        .filter(|name| !keep.contains(name))
        .collect();
    let extra_casks: Vec<String> = cellar::installed_casks(&paths)
        .into_iter()
        .filter(|token| !wanted_casks.contains(token))
        .collect();
    if extra_formulae.is_empty() && extra_casks.is_empty() {
        return Ok(0);
    }
    if !force {
        if !extra_formulae.is_empty() {
            ui::ohai("Would uninstall formulae:");
            ui::say(format_args!("{}", extra_formulae.join("\n")));
        }
        if !extra_casks.is_empty() {
            ui::ohai("Would uninstall casks:");
            ui::say(format_args!("{}", extra_casks.join("\n")));
        }
        ui::say(format_args!(
            "Run `fm bundle cleanup --force` with the same options to make these changes."
        ));
        return Ok(1);
    }
    for name in &extra_formulae {
        for keg in cellar::kegs(&paths, name) {
            super::uninstall::remove_keg(&paths, &keg, false)?;
        }
    }
    if !extra_casks.is_empty() {
        super::cask::uninstall(ctx, &extra_casks, true, false, false)?;
    }
    Ok(0)
}
