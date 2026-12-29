//! `install`, `reinstall`, `upgrade`, `fetch` and `postinstall`.

use super::Ctx;
use crate::args::Args;
use anyhow::{Result, bail};
use ferment_core::cask::{CaskOptions, fetch::Queue};
use ferment_core::cellar;
use ferment_core::install::{self, InstallOptions, Mode};
use ferment_core::ui;

fn options(ctx: &Ctx, args: &mut Args) -> Result<InstallOptions> {
    let mut options = InstallOptions {
        force: args.flag(&["--force", "-f"]),
        dry_run: args.flag(&["--dry-run", "-n"]),
        ignore_dependencies: args.flag(&["--ignore-dependencies"]),
        only_dependencies: args.flag(&["--only-dependencies"]),
        skip_link: args.flag(&["--skip-link"]),
        skip_post_install: args.flag(&["--skip-post-install"]),
        overwrite: args.flag(&["--overwrite"]),
        as_dependency: args.flag(&["--as-dependency"]),
        verbose: ctx.verbose,
        quiet: ctx.quiet,
        timings: ctx.debug,
        for_dependent: false,
    };
    if options.ignore_dependencies && options.only_dependencies {
        bail!(
            "Invalid usage: Options --ignore-dependencies and --only-dependencies are mutually exclusive.\nUse --ignore-dependencies to install only the named packages, or --only-dependencies to install only their dependencies"
        );
    }
    // Flags brew accepts that change nothing for a bottle install. The
    // cask flags were taken by `cask::parse_flags` already.
    args.flag(&[
        "-y",
        "--no-ask",
        "--ask",
        "--force-bottle",
        "--display-times",
        "--keep-tmp",
        "--debug-symbols",
    ]);
    if args.flag(&[
        "--build-from-source",
        "-s",
        "--HEAD",
        "--build-bottle",
        "--interactive",
        "-i",
        "--git",
        "-g",
        "--include-test",
    ]) {
        ui::warn(
            "ferment installs bottles only; build flags are ignored. Use `brew` to build from source.",
        );
    }
    options.verbose |= args.verbose;
    Ok(options)
}

/// `--cask` and `--formula`, which brew does not allow together.
fn kind_flags(args: &mut Args) -> Result<(bool, bool)> {
    let cask_only = args.flag(&["--cask", "--casks"]);
    let formula_only = args.flag(&["--formula", "--formulae"]);
    if cask_only && formula_only {
        bail!(
            "Invalid usage: Options --cask and --formula are mutually exclusive.\nUse one of them, or neither to let fm decide for each name"
        );
    }
    Ok((cask_only, formula_only))
}

/// Split named arguments into formulae and casks. `--cask` forces casks;
/// otherwise a name is a formula when the index has it, else a cask.
fn split_kinds(
    ctx: &mut Ctx,
    names: &[String],
    cask_only: bool,
    formula_only: bool,
) -> Result<(Vec<String>, Vec<String>)> {
    if cask_only {
        return Ok((Vec::new(), names.to_vec()));
    }
    let paths = ctx.config.paths.clone();
    let index = ctx.index()?;
    let mut formulae = Vec::new();
    let mut casks = Vec::new();
    for name in names {
        if let Some((tap, item)) = ferment_core::tap::split_full_name(name)
            .filter(|(tap, _)| !tap.is_official() && !formula_only)
            && ferment_core::tap::tap(&paths, &tap, None, true).is_ok()
            && ferment_core::tap::find_formula_file(&paths, &tap, &item).is_none()
            && ferment_core::tap::find_cask_file(&paths, &tap, &item).is_some()
        {
            casks.push(name.clone());
        } else if let Some(full) = ferment_core::tap::installed_full_name(&paths, name) {
            // An installed tap formula keeps resolving to its tap.
            formulae.push(full);
        } else if formula_only || index.resolve_formula(name).is_some() || is_tap_name(name) {
            formulae.push(name.clone());
        } else if index.resolve_cask(name).is_some() {
            casks.push(name.clone());
        } else if let [full] = ferment_core::tap::find_in_taps(&paths, name).as_slice() {
            formulae.push(full.clone());
        } else {
            bail!(
                "No available formula or cask with the name \"{name}\".\nSearch for it with `fm search {name}`"
            );
        }
    }
    Ok((formulae, casks))
}

/// `user/repo/name` from a third-party tap (not `homebrew/core` or
/// `homebrew/cask`).
pub(super) fn is_tap_name(name: &str) -> bool {
    ferment_core::tap::split_full_name(name).is_some_and(|(tap, _)| !tap.is_official())
}

/// Install tap formulae: their core dependencies first through the bottle
/// plan, then each formula from its source with the Ruby subset.
fn run_tap_formulae(
    ctx: &mut Ctx,
    names: &[String],
    options: &InstallOptions,
    casks: &mut Queue,
) -> Result<u8> {
    let config = ctx.config.clone();
    let mut code = 0;
    for name in names {
        let formula = match ferment_core::tap::load_formula(&config, name, options.quiet) {
            Ok(formula) => formula,
            // An untrusted, broken or not yet supported tap formula fails
            // alone, like brew; the other names still install.
            Err(error) => {
                ui::error(&format!("{error:#}"));
                code = 1;
                continue;
            }
        };
        if let Some(needs) = ferment_core::tap::not_yet_supported(&formula) {
            ui::error(&needs.to_string());
            code = 1;
            continue;
        }
        // A bare name that homebrew/core lacks is a formula of the same tap.
        let index = ferment_core::store::open_index(&config).ok();
        // A formula built from source needs its build dependencies too.
        let built = formula.record.get("bottle_checksum").is_none();
        let deps: Vec<String> =
            ferment_core::tap::runtime_dependency_names(&formula.record, &config.platform)
                .into_iter()
                .chain(if built {
                    ferment_core::tap::build_dependency_names(&formula.record, &config.platform)
                } else {
                    Vec::new()
                })
                .map(|dep| {
                    let in_core = index
                        .as_ref()
                        .is_some_and(|index| index.resolve_formula(&dep).is_some());
                    if dep.contains('/')
                        || in_core
                        || ferment_core::tap::find_formula_file(&config.paths, &formula.tap, &dep)
                            .is_none()
                    {
                        dep
                    } else {
                        format!("{}/{dep}", formula.tap.full())
                    }
                })
                .collect();
        if !deps.is_empty() && !options.ignore_dependencies {
            let dep_options = InstallOptions {
                as_dependency: true,
                for_dependent: true,
                force: false,
                ..options.clone()
            };
            // Like brew, a formula whose dependency failed is not installed.
            if run_formulae(ctx, &deps, Mode::Install, &dep_options, casks)? != 0 {
                ui::error(&format!(
                    "{name} was not installed because a dependency failed (see above). Fix that dependency, for example with `fm trust`, and install {name} again"
                ));
                code = 1;
                continue;
            }
        }
        let installed = cellar::kegs(&config.paths, &formula.name);
        let version = formula
            .record
            .get("stable_version")
            .and_then(serde_json::Value::as_str)
            .unwrap_or("");
        let version = match formula
            .record
            .get("revision")
            .and_then(serde_json::Value::as_u64)
        {
            Some(revision) if revision > 0 => format!("{version}_{revision}"),
            _ => version.to_owned(),
        };
        if installed.iter().any(|keg| keg.version == version) && !options.force {
            if options.for_dependent {
                continue;
            }
            ui::warn(&format!(
                "{name} {version} is already installed and up-to-date.\nTo reinstall {version}, run:\n  fm reinstall {name}"
            ));
            continue;
        }
        if options.dry_run {
            ui::say(format_args!("Would install {name} {version}"));
            continue;
        }
        let previous_request = installed
            .last()
            .and_then(|keg| keg.receipt())
            .map(|receipt| receipt.on_request());
        let keg = match ferment_core::tap::install_formula(
            &config,
            &formula,
            previous_request.unwrap_or(!options.as_dependency),
            options.quiet,
        ) {
            Ok(keg) => keg,
            Err(error) => {
                ui::error(&format!("{error:#}"));
                code = 1;
                continue;
            }
        };
        // An upgrade removes the replaced versions, unless pinned.
        for old in installed.iter().filter(|old| old.version != keg.version) {
            if cellar::pinned_version(&config.paths, &old.name).as_deref()
                != Some(old.version.as_str())
            {
                let _ = ferment_core::link::unlink(&config.paths, old, false);
                let _ = install::make_writable_and_remove(&old.path);
            }
        }
    }
    Ok(code)
}

/// Install formulae, then casks, and download both in one batch.
pub(super) fn run(
    ctx: &mut Ctx,
    (formulae, formula_mode): (&[String], Mode),
    (casks, cask_mode): (&[String], Mode),
    options: &InstallOptions,
    cask_options: CaskOptions,
) -> Result<u8> {
    if casks.is_empty() {
        return run_formulae(ctx, formulae, formula_mode, options, &mut Queue::default());
    }
    if !formulae.is_empty() {
        // The casks are planned first, so they need the package list that
        // `run_formulae` would refresh.
        ferment_core::store::auto_update(&ctx.config);
        ctx.reload_index();
    }
    let mut plan = super::cask::plan(ctx, casks, options, cask_options, cask_mode)?;
    let code = run_formulae(ctx, formulae, formula_mode, options, &mut plan.downloads)?;
    Ok(code | plan.install(ctx, options)?)
}

/// Install formulae. The first batch of bottles that is downloaded takes the
/// queued cask downloads with it.
fn run_formulae(
    ctx: &mut Ctx,
    names: &[String],
    mode: Mode,
    options: &InstallOptions,
    casks: &mut Queue,
) -> Result<u8> {
    if names.is_empty() {
        return Ok(0);
    }
    let (taps, names): (Vec<String>, Vec<String>) =
        names.iter().cloned().partition(|name| is_tap_name(name));
    let mut tap_code = 0;
    if !taps.is_empty() {
        let options = InstallOptions {
            force: options.force || mode == Mode::Reinstall,
            ..options.clone()
        };
        tap_code = run_tap_formulae(ctx, &taps, &options, casks)?;
        if names.is_empty() {
            return Ok(tap_code);
        }
    }
    let names = names.as_slice();
    ferment_core::store::auto_update(&ctx.config);
    ctx.reload_index();
    let config = ctx.config.clone();
    let index = ctx.index()?;
    let plan = install::plan(&config, index, names, mode, options)?;
    for (name, version) in &plan.up_to_date {
        if options.for_dependent {
            continue;
        }
        // An install stopped before its link step leaves the keg unlinked.
        let unlinked = || {
            ferment_core::cellar::linked_version(&config.paths, name).is_none()
                && index.formula_id(name).is_some_and(|id| {
                    index.formula_flags(id) & ferment_core::index::formula_flags::KEG_ONLY == 0
                })
        };
        if mode == Mode::Upgrade {
            ui::warn(&format!("{name} {version} already installed"));
        } else if unlinked() {
            ui::warn(&format!(
                "{name} {version} is already installed, it's just not linked.\nTo link this version, run:\n  fm link {name}"
            ));
        } else {
            ui::warn(&format!(
                "{name} {version} is already installed and up-to-date.\nTo reinstall {version}, run:\n  fm reinstall {name}"
            ));
        }
    }
    if options.dry_run {
        if !plan.steps.is_empty() {
            let verb = if mode == Mode::Upgrade {
                "upgrade"
            } else {
                "install"
            };
            ui::ohai(&format!(
                "Would {verb} {} formula{}:",
                plan.steps.len(),
                if plan.steps.len() == 1 { "" } else { "e" }
            ));
            for step in &plan.steps {
                match &step.action {
                    install::Action::Upgrade { from } => {
                        ui::say(format_args!("{} {from} -> {}", step.name, step.pkg_version))
                    }
                    _ => ui::say(format_args!("{} {}", step.name, step.pkg_version)),
                }
            }
        }
        return Ok(tap_code);
    }
    let outcome = install::execute(&config, index, &plan, options, casks)?;
    install::print_caveats(&outcome);
    for (name, error) in &outcome.failures {
        ui::error(&format!("{name}: {error:#}"));
    }
    Ok(tap_code | u8::from(!outcome.failures.is_empty()))
}

/// brew's `Trust.trust_fully_qualified_items!`: a `user/repo/name` the user
/// typed is trusted (as a formula, or a cask when only the tap has a cask of
/// that name or `--cask` is given) before it loads. Taps it first.
fn trust_named(ctx: &Ctx, names: &[String], cask_only: bool, formula_only: bool) -> Result<()> {
    let paths = &ctx.config.paths;
    for name in names {
        let Some((tap, item)) =
            ferment_core::tap::split_full_name(name).filter(|(tap, _)| !tap.is_official())
        else {
            continue;
        };
        ferment_core::tap::tap(paths, &tap, None, true)?;
        let formula =
            !cask_only && ferment_core::tap::find_formula_file(paths, &tap, &item).is_some();
        let cask = !formula_only && ferment_core::tap::find_cask_file(paths, &tap, &item).is_some();
        let kind = if formula {
            ferment_core::trust::Kind::Formula
        } else if cask {
            ferment_core::trust::Kind::Cask
        } else {
            continue;
        };
        if ferment_core::trust::item_trusted(paths, kind, &tap, &item) {
            continue;
        }
        let entry = ferment_core::trust::item_entry(paths, &tap, &item);
        if ferment_core::trust::update(kind, &entry, true)? {
            eprintln!("==> Trusted {} {}/{item}", kind.name(), tap.full());
        }
    }
    Ok(())
}

pub fn install(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let cask_flags = super::cask::parse_flags(args)?;
    let (cask_only, formula_only) = kind_flags(args)?;
    let options = options(ctx, args)?;
    let names = args.named()?;
    if names.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 formula or cask argument.\nExample: fm install wget"
        );
    }
    if !options.dry_run {
        trust_named(ctx, &names, cask_only, formula_only)?;
    }
    let (formulae, casks) = split_kinds(ctx, &names, cask_only, formula_only)?;
    let code = run(
        ctx,
        (&formulae, Mode::Install),
        (&casks, Mode::Install),
        &options,
        cask_flags,
    )?;
    // brew's `global_post_install` (Linux `lib/ld.so` and GCC links) runs
    // after any install, not only bottle pours.
    if !options.dry_run {
        ferment_core::install::linux_global_setup(&ctx.config)?;
    }
    Ok(code)
}

pub fn reinstall(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let cask_flags = super::cask::parse_flags(args)?;
    let (cask_only, formula_only) = kind_flags(args)?;
    let options = options(ctx, args)?;
    let names = args.named()?;
    if names.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 formula or cask argument.\nExample: fm reinstall wget"
        );
    }
    if !options.dry_run {
        trust_named(ctx, &names, cask_only, formula_only)?;
    }
    let (mut formulae, casks) = split_kinds(ctx, &names, cask_only, formula_only)?;
    let mut code = 0;
    let mut pinned: Vec<String> = Vec::new();
    for name in &formulae {
        let canonical = ctx
            .index()?
            .resolve_formula(name)
            .map(|id| ctx.index().map(|index| index.formula_name(id).to_owned()));
        let canonical = match canonical {
            Some(found) => found?,
            None => name.clone(),
        };
        // The rack of `user/repo/name` is `Cellar/name`.
        let rack = canonical.rsplit('/').next().unwrap_or(&canonical);
        if cellar::kegs(&ctx.config.paths, rack).is_empty() {
            bail!("{canonical} is not installed. Run `fm install {canonical}` instead");
        }
        if cellar::pinned_version(&ctx.config.paths, rack).is_some() {
            ui::error(&format!(
                "{canonical} is pinned. You must unpin it to reinstall."
            ));
            pinned.push(name.clone());
            code = 1;
        }
    }
    formulae.retain(|name| !pinned.contains(name));
    Ok(code
        | run(
            ctx,
            (&formulae, Mode::Reinstall),
            (&casks, Mode::Reinstall),
            &options,
            cask_flags,
        )?)
}

pub fn upgrade(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let cask_flags = super::cask::parse_flags(args)?;
    let (cask_only, formula_only) = kind_flags(args)?;
    let greedy = args.flag(&["--greedy", "-g"]);
    let greedy_latest = args.flag(&["--greedy-latest"]);
    let greedy_auto = args.flag(&["--greedy-auto-updates"]);
    args.flag(&["--fetch-HEAD"]);
    let options = options(ctx, args)?;
    let names = args.named()?;
    ferment_core::store::auto_update(&ctx.config);
    ctx.reload_index();
    let mut self_updates = Vec::new();
    let (formulae, casks) = if names.is_empty() {
        let config = ctx.config.clone();
        let index = ctx.index()?;
        let formulae: Vec<String> = if cask_only {
            Vec::new()
        } else {
            let racks = ferment_core::query::installed::racks(&config.paths);
            install::outdated_names(&racks, index)
                .into_iter()
                .filter(|name| cellar::pinned_version(&config.paths, name).is_none())
                .chain(
                    ferment_core::tap::outdated_formulae(&config, &racks)
                        .into_iter()
                        .map(|(full, _, _)| full)
                        .filter(|full| {
                            cellar::pinned_version(
                                &config.paths,
                                full.rsplit('/').next().unwrap_or(full),
                            )
                            .is_none()
                        }),
                )
                .collect()
        };
        let casks = if formula_only {
            Vec::new()
        } else {
            super::cask::outdated_tokens(
                ctx,
                greedy,
                greedy_latest,
                greedy_auto,
                (!options.dry_run).then_some(&mut self_updates),
            )?
        };
        (formulae, casks)
    } else {
        if !options.dry_run {
            trust_named(ctx, &names, cask_only, formula_only)?;
        }
        split_kinds(ctx, &names, cask_only, formula_only)?
    };
    let mut code = run(
        ctx,
        (&formulae, Mode::Upgrade),
        (&casks, Mode::Upgrade),
        &options,
        cask_flags,
    )?;
    code |= super::cask::refresh(ctx, &self_updates, false)?;
    // brew upgrades itself in `brew update`; ferment's `fm update` only
    // refreshes package data, so a full `fm upgrade` also upgrades ferment.
    if names.is_empty() && !cask_only {
        code |= super::self_update::upgrade_self(ctx, options.dry_run)?;
    }
    Ok(code)
}

pub fn fetch(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let cask_only = args.flag(&["--cask", "--casks"]);
    let formula_only = args.flag(&["--formula", "--formulae"]);
    let deps = args.flag(&["--deps"]);
    let force_bottle = args.flag(&["--force-bottle"]);
    let force = args.flag(&["--force", "-f"]);
    args.flag(&["--retry"]);
    let names = args.named()?;
    if cask_only {
        for (set, other) in [
            (formula_only, "--formula"),
            (deps, "--deps"),
            (force_bottle, "--force-bottle"),
        ] {
            if set {
                bail!(
                    "Invalid usage: Options --cask and {other} are mutually exclusive.\nRemove {other} to fetch casks, or remove --cask to fetch formulae"
                );
            }
        }
        if names.is_empty() {
            bail!(
                "Invalid usage: This command requires at least 1 cask argument.\nExample: fm fetch --cask firefox"
            );
        }
        return super::cask::fetch_casks(ctx, &names, force);
    }
    if names.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 formula argument.\nExample: fm fetch wget"
        );
    }
    let config = ctx.config.clone();
    let index = ctx.index()?;
    let mut ids = Vec::new();
    for name in &names {
        let id = index
            .resolve_formula(name)
            .ok_or_else(|| anyhow::anyhow!("No available formula with the name \"{name}\"."))?;
        if deps {
            ids.extend(
                install::runtime_closure(index, id)?
                    .into_iter()
                    .map(|(dep, _)| dep),
            );
        }
        ids.push(id);
    }
    let mut seen = std::collections::HashSet::new();
    ids.retain(|id| seen.insert(*id));
    let mut jobs = Vec::new();
    for id in ids {
        let record = index.formula_record(id)?;
        jobs.push(install::bottle_job(&config, index, id, &record)?);
    }
    let staging =
        install::staging_root(&config.paths).join(format!("ferment-fetch-{}", std::process::id()));
    std::fs::create_dir_all(&staging)?;
    let runtime = ferment_core::runtime()?;
    let results = runtime.block_on(ferment_core::download::fetch_all(
        &config,
        jobs,
        &staging,
        std::sync::Arc::new(ferment_core::progress::Bars::start()),
        |job, result| match result {
            Ok(staged) => ui::say_download(format_args!(
                "Downloaded to: {}",
                staged.cache_path.display()
            )),
            Err(error) => ui::error(&format!("{}: {error:#}", job.name)),
        },
    ))?;
    let _ = std::fs::remove_dir_all(&staging);
    Ok(u8::from(results.iter().any(Result::is_err)))
}

pub fn postinstall(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let names = args.named()?;
    if names.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 installed formula argument.\nExample: fm postinstall openssl@3"
        );
    }
    let config = ctx.config.clone();
    let index = ctx.index()?;
    for name in names {
        let id = index
            .resolve_formula(&name)
            .ok_or_else(|| anyhow::anyhow!("No available formula with the name \"{name}\"."))?;
        let canonical = index.formula_name(id).to_owned();
        let keg = cellar::current_keg(&config.paths, &canonical).ok_or_else(|| {
            anyhow::anyhow!("{canonical} is not installed. Run `fm install {canonical}` first")
        })?;
        let record = index.formula_record(id)?;
        ui::ohai(&format!("Postinstalling {canonical}"));
        ferment_core::post_install::run(&config, &keg, &record)?;
    }
    Ok(0)
}
