//! Cask fetch, install, reinstall, upgrade, uninstall and outdated: glue between
//! the command line and `ferment_core::cask`.

use super::{Config, Ctx, Index};
use crate::args::Args;
use anyhow::{Context as _, Result, bail};
use ferment_core::cask::installer::{self, Action, Greedy, Meta, OutdatedCask, Prepared};
use ferment_core::cask::{self, CaskOptions, fetch, state};
use ferment_core::install::{InstallOptions, Mode};
use ferment_core::{tap, ui};
use serde_json::Map;

/// Consume the cask-only flags (`--appdir=`, `--fontdir=`, `--language=`,
/// `--require-sha`, `--[no-]binaries`, `--[no-]quarantine`, `--adopt`,
/// `--skip-cask-deps`, `--zap`, `--no-quit`) and read `HOMEBREW_CASK_OPTS`.
/// Call it before the generic install options are parsed.
pub fn parse_flags(args: &mut Args) -> Result<CaskOptions> {
    let home = cask::home();
    let mut options = env_options()?;
    let mut explicit = Map::new();
    for (key, _) in cask::DIRS {
        let flag = cask::dir_flag(key);
        if let Some(value) = args.value(&flag) {
            cask::apply_flag(&flag, Some(&value), &mut explicit, &mut options, &home)?;
        }
    }
    if let Some(value) = args.value("--language") {
        cask::apply_flag(
            "--language",
            Some(&value),
            &mut explicit,
            &mut options,
            &home,
        )?;
    }
    for flag in [
        "--require-sha",
        "--no-binaries",
        "--binaries",
        "--no-quarantine",
        "--quarantine",
    ] {
        if args.flag(&[flag]) {
            cask::apply_flag(flag, None, &mut explicit, &mut options, &home)?;
        }
    }
    options.explicit = explicit;
    options.adopt = args.flag(&["--adopt"]);
    options.skip_cask_deps = args.flag(&["--skip-cask-deps"]);
    options.zap = args.flag(&["--zap"]);
    options.no_quit =
        args.flag(&["--no-quit"]) || std::env::var_os("HOMEBREW_NO_UPGRADE_QUIT_CASKS").is_some();
    Ok(options)
}

/// The cask options from `HOMEBREW_CASK_OPTS` alone, for commands without
/// cask flags (`bundle`, `uninstall`).
pub fn env_options() -> Result<CaskOptions> {
    let mut options = CaskOptions::default();
    cask::apply_env_opts(&mut options, &cask::home())?;
    options.run_scripts = std::env::var_os("FERMENT_CASK_NO_SCRIPTS").is_none();
    Ok(options)
}

/// Resolve the cask for this machine, keeping its source name for flight blocks.
/// Fetch stops here, before install checks, dependencies or scripts. Errors
/// name the cask, so callers print them as they are.
fn prepare(
    config: &Config,
    index: &Index,
    token: &str,
    options: &CaskOptions,
) -> Result<(String, Prepared)> {
    // A qualified name must use the local checkout when testing edits to homebrew/cask.
    // One spelling per tap cask (`Acme/homebrew-tools/Widget` is `acme/tools/widget`).
    let normal =
        |name: &str| tap::split_full_name(name).map(|(tap, name)| format!("{}/{name}", tap.full()));
    let qualified = normal(token);
    if (qualified.is_none() || std::env::var_os("HOMEBREW_NO_INSTALL_FROM_API").is_none())
        && let Some(id) = index.resolve_cask(qualified.as_deref().unwrap_or(token))
    {
        let canonical = index.cask_token(id);
        let prepared = index
            .cask_json(id)
            .and_then(|json| Prepared::new(config, canonical, &json, options))
            .with_context(|| canonical.to_owned())?;
        return Ok((canonical.to_owned(), prepared));
    }
    // A bare token outside the API can name an installed tap cask.
    let full = if let Some(qualified) = qualified {
        qualified
    } else if !token.contains('/')
        && let Some(full) =
            state::installed_tap_full_name(&config.paths, token).and_then(|full| normal(&full))
    {
        full
    } else {
        bail!(
            "Cask '{token}' is unavailable: No Cask with this name exists. Search for it with `fm search --cask {token}`"
        );
    };
    let prepared = tap::load_cask_json(config, &full, options.quiet)
        .and_then(|(canonical, json)| Prepared::new(config, &canonical, &json, options))
        .with_context(|| full.clone())?;
    Ok((full, prepared))
}

/// `fm fetch --cask`: download casks into the cache without installing them.
/// As in brew, every name is resolved before anything is downloaded.
pub fn fetch_casks(ctx: &mut Ctx, tokens: &[String], force: bool) -> Result<u8> {
    let config = ctx.config.clone();
    let mut options = env_options()?;
    options.quiet = ctx.quiet;
    let index = ctx.index()?;
    let mut names: Vec<&String> = Vec::new();
    for token in tokens {
        if !names.contains(&token) {
            names.push(token);
        }
    }
    let mut jobs: Vec<fetch::FetchJob> = Vec::new();
    let mut sources: Vec<String> = Vec::new();
    let mut failed = false;
    for token in names {
        let job = prepare(&config, index, token, &options).and_then(|(source, prepared)| {
            let job = prepared
                .fetch_job(&options)
                .with_context(|| source.clone())?;
            Ok((source, job))
        });
        match job {
            Ok((source, job)) if !sources.contains(&source) => {
                sources.push(source);
                jobs.push(job);
            }
            Ok(_) => {}
            Err(error) => {
                ui::error(&format!("{error:#}"));
                failed = true;
            }
        }
    }
    if failed {
        return Ok(1);
    }
    if sources.len() > 1 {
        ui::say(format_args!("Fetching: {}", sources.join(", ")));
    }
    if force {
        for job in &jobs {
            // A URL can have cached files under more than one name; brew's
            // force reads none of them.
            while let Some(cached) = fetch::find_cached(&config, &job.url) {
                std::fs::remove_file(&cached).with_context(|| {
                    format!(
                        "remove the cached download {} for --force. Check that you can write to it, or delete it by hand",
                        cached.display()
                    )
                })?;
            }
        }
    }
    let runtime = ferment_core::runtime()?;
    // Distinct taps can share a token or download URL: finish the downloads
    // that would write the same cache path before starting the next one.
    let mut failed = false;
    while !jobs.is_empty() {
        let mut batch: Vec<fetch::FetchJob> = Vec::new();
        let mut rest = Vec::new();
        for job in jobs {
            if batch
                .iter()
                .any(|other| other.token == job.token || other.url == job.url)
            {
                rest.push(job);
            } else {
                batch.push(job);
            }
        }
        jobs = rest;
        let results = runtime.block_on(fetch::fetch_all(
            &config,
            batch,
            std::sync::Arc::new(ferment_core::progress::Bars::start()),
            |job, result| match result {
                Ok(_) if options.quiet => {}
                Ok(file) => {
                    if !file.from_cache {
                        ui::say(format_args!("Downloaded to: {}", file.path.display()));
                    }
                    ui::say(format_args!("SHA-256: {}", file.sha256));
                }
                Err(error) => ui::error(&format!("{}: {error:#}", job.token)),
            },
        ))?;
        failed |= results.iter().any(Result::is_err);
    }
    Ok(u8::from(failed))
}

/// One cask to install, with its action and whether it was named.
struct Planned {
    prepared: Prepared,
    action: Action,
    on_request: bool,
    from: Option<String>,
}

/// Casks that passed their checks. `downloads` can join the batch of another
/// install before `install` runs, which downloads what is still queued.
pub struct Plan {
    planned: Vec<Planned>,
    /// The formulae the casks depend on.
    formulae: Vec<String>,
    /// The download of each planned cask, or why it has none.
    jobs: Vec<Result<fetch::FetchJob>>,
    pub downloads: fetch::Queue,
    options: CaskOptions,
    mode: Mode,
    /// The exit code so far: 1 when a cask failed its checks.
    code: u8,
}

pub fn plan(
    ctx: &mut Ctx,
    tokens: &[String],
    options: &InstallOptions,
    mut cask_options: CaskOptions,
    mode: Mode,
) -> Result<Plan> {
    cask_options.force = options.force;
    cask_options.dry_run = options.dry_run;
    cask_options.verbose = options.verbose;
    cask_options.quiet = options.quiet;
    if cask_options.adopt && cask_options.force {
        bail!(
            "Options --adopt and --force are mutually exclusive. Use --adopt to keep an existing app, or --force to replace it"
        );
    }
    let config = ctx.config.clone();
    let paths = config.paths.clone();
    let mut code = 0u8;
    let mut planned: Vec<Planned> = Vec::new();
    let mut formulae: Vec<String> = Vec::new();
    {
        let index = ctx.index()?;
        // Depth-first so dependencies come before the casks that need them.
        let mut stack: Vec<(String, bool)> = tokens
            .iter()
            .rev()
            .map(|token| (token.clone(), true))
            .collect();
        let mut seen: Vec<String> = Vec::new();
        let mut waiting: Vec<String> = Vec::new();
        while let Some((token, named)) = stack.pop() {
            let (token, mut prepared) = match prepare(&config, index, &token, &cask_options) {
                Ok(found) => found,
                Err(error) => {
                    ui::error(&format!("{error:#}"));
                    code = 1;
                    continue;
                }
            };
            let canonical = prepared.token.clone();
            if seen.contains(&canonical) {
                continue;
            }
            // Flight blocks run from the cask's Ruby file: the tap's file, or
            // homebrew/cask's source checked against the API's checksum.
            if prepared.has_ruby_blocks() {
                let source = if tap::split_full_name(&token).is_some() {
                    tap::cask_ruby_source(&config, &token)
                } else {
                    index
                        .resolve_cask(&canonical)
                        .ok_or_else(|| anyhow::anyhow!("{canonical} is not in the package index"))
                        .and_then(|id| ferment_core::source::core_cask(&config, index, id))
                        .and_then(|path| {
                            std::fs::read_to_string(&path).map_err(|error| {
                                anyhow::anyhow!("read {}: {error}", path.display())
                            })
                        })
                };
                match source {
                    Ok(source) => prepared.ruby_source = Some(source),
                    Err(error) => {
                        ui::error(&format!(
                            "{canonical}: its preflight/postflight blocks need the cask's Ruby file: {error:#}"
                        ));
                        code = 1;
                        continue;
                    }
                }
            }
            let installed = state::installed_version(&paths, &canonical);
            let current = prepared.version().to_owned();
            let action = match (mode, &installed) {
                (_, Some(_)) if !named => None,
                // A missing dependency is installed, also by an upgrade.
                (_, None) if !named => Some(Action::Install),
                (Mode::Install, None) | (Mode::Reinstall, None) => Some(Action::Install),
                (Mode::Reinstall, Some(_)) => Some(Action::Reinstall),
                (Mode::Upgrade, None) => {
                    ui::error(&format!(
                        "Cask '{canonical}' is not installed. Install it with `fm install --cask {canonical}`"
                    ));
                    code = 1;
                    None
                }
                (Mode::Install | Mode::Upgrade, Some(version)) => {
                    if *version == current && current != "latest" {
                        ui::warn(&format!(
                            "Not upgrading {canonical}, the latest version is already installed"
                        ));
                        None
                    } else if mode == Mode::Install
                        && std::env::var_os("HOMEBREW_NO_INSTALL_UPGRADE").is_some()
                    {
                        ui::warn(&format!(
                            "{canonical} {version} is installed but outdated. Upgrade it with `fm upgrade --cask {canonical}`"
                        ));
                        None
                    } else if prepared.record.auto_updates == Some(true)
                        && !ferment_core::outdated::auto_updates_outdated(
                            &prepared.record.raw_artifacts,
                            &state::metadata_dir(&paths, &prepared.token),
                            version,
                            &current,
                            true,
                        )
                    {
                        // The app updated itself to `current` or newer.
                        ui::warn(&format!(
                            "Not upgrading {canonical}, no newer app version was detected. To install {current} anyway, run `fm reinstall --cask {canonical}`"
                        ));
                        None
                    } else if mode == Mode::Upgrade && state::is_pinned(&paths, &canonical) {
                        ui::warn(&format!(
                            "Not upgrading {canonical}, it is pinned. Unpin it with `fm unpin {canonical}`"
                        ));
                        None
                    } else {
                        Some(Action::Upgrade)
                    }
                }
            };
            seen.push(canonical.clone());
            let Some(action) = action else { continue };
            if let Err(error) = prepared.check(&config) {
                ui::error(&format!("{error:#}"));
                code = 1;
                continue;
            }
            if let Some(conflict) = prepared
                .conflicts()
                .into_iter()
                .find(|other| state::installed_version(&paths, other).is_some())
            {
                ui::error(&format!(
                    "Cask '{canonical}' conflicts with '{conflict}'. Uninstall it first with `fm uninstall --cask {conflict}`"
                ));
                code = 1;
                continue;
            }
            for formula in prepared.dependencies("formula") {
                if !formulae.contains(&formula) {
                    formulae.push(formula);
                }
            }
            let cask_deps: Vec<String> = prepared
                .dependencies("cask")
                .into_iter()
                .filter(|dep| {
                    state::installed_version(&paths, dep).is_none()
                        && !planned.iter().any(|item| item.prepared.token == *dep)
                })
                .collect();
            if !cask_deps.is_empty() && cask_options.skip_cask_deps {
                ui::warn(&format!(
                    "Skipping the cask dependencies of {canonical}: {}",
                    cask_deps.join(", ")
                ));
            } else if !cask_deps.is_empty() {
                // Back after its dependencies, and some are still missing:
                // they failed (errors above) or need this cask themselves.
                // Only this cask stops; the others go on.
                if waiting.contains(&canonical) {
                    let deps = cask_deps.join(", ");
                    if cask_deps.iter().any(|dep| waiting.contains(dep)) {
                        ui::error(&format!(
                            "Cask '{canonical}' depends on itself through {deps}. Report it to the cask's maintainers"
                        ));
                    } else {
                        ui::error(&format!(
                            "Cask '{canonical}' was not installed because its cask dependencies failed: {deps}. Fix the errors above and try again"
                        ));
                    }
                    // Reported: casks that need it see a failed dependency.
                    waiting.retain(|item| *item != canonical);
                    code = 1;
                    continue;
                }
                // Revisit this cask after its dependencies.
                waiting.push(canonical.clone());
                seen.retain(|item| *item != canonical);
                stack.push((token.clone(), named));
                for dep in cask_deps.into_iter().rev() {
                    stack.push((dep, false));
                }
                continue;
            }
            planned.push(Planned {
                prepared,
                action,
                on_request: named,
                from: installed,
            });
        }
    }
    let jobs: Vec<Result<fetch::FetchJob>> = planned
        .iter()
        .map(|item| item.prepared.fetch_job(&cask_options))
        .collect();
    let downloads = fetch::Queue {
        jobs: jobs.iter().flatten().cloned().collect(),
        results: Vec::new(),
        quiet: cask_options.quiet,
    };
    Ok(Plan {
        planned,
        formulae,
        jobs,
        downloads,
        options: cask_options,
        mode,
        code,
    })
}

impl Plan {
    pub fn install(self, ctx: &mut Ctx, options: &InstallOptions) -> Result<u8> {
        let Plan {
            planned,
            mut formulae,
            jobs,
            mut downloads,
            options: cask_options,
            mode,
            mut code,
        } = self;
        let config = ctx.config.clone();
        let paths = config.paths.clone();
        if planned.is_empty() {
            return Ok(code);
        }

        if cask_options.dry_run {
            let verb = if mode == Mode::Upgrade {
                "upgrade"
            } else {
                "install"
            };
            let noun = if planned.len() == 1 { "cask" } else { "casks" };
            ui::ohai(&format!("Would {verb} {} {noun}:", planned.len()));
            for item in &planned {
                match &item.from {
                    Some(from) if item.action == Action::Upgrade => ui::say(format_args!(
                        "{} {from} -> {}",
                        item.prepared.token,
                        item.prepared.version()
                    )),
                    _ => ui::say(format_args!(
                        "{} {}",
                        item.prepared.token,
                        item.prepared.version()
                    )),
                }
            }
            return Ok(code);
        }

        formulae.retain(|formula| ferment_core::cellar::kegs(&paths, formula).is_empty());
        if !formulae.is_empty() {
            ui::ohai(&format!("Installing dependencies: {}", formulae.join(", ")));
            let index = ctx.index()?;
            let dependency_options = InstallOptions {
                as_dependency: true,
                ..options.clone()
            };
            let plan = ferment_core::install::plan(
                &config,
                index,
                &formulae,
                Mode::Install,
                &dependency_options,
            )?;
            let outcome = ferment_core::install::execute(
                &config,
                index,
                &plan,
                &dependency_options,
                &mut downloads,
            )?;
            if let Some((name, error)) = outcome.failures.first() {
                bail!("the formula dependency {name} could not be installed: {error:#}");
            }
        }

        let upgrades: Vec<&Planned> = planned
            .iter()
            .filter(|item| item.action == Action::Upgrade)
            .collect();
        if mode == Mode::Upgrade && !upgrades.is_empty() {
            let noun = if upgrades.len() == 1 {
                "package"
            } else {
                "packages"
            };
            ui::ohai(&format!("Upgrading {} outdated {noun}:", upgrades.len()));
            for item in &upgrades {
                ui::say(format_args!(
                    "{} {} -> {}",
                    item.prepared.token,
                    item.from.as_deref().unwrap_or(""),
                    item.prepared.version()
                ));
            }
        }

        if !downloads.jobs.is_empty() {
            if !downloads.quiet {
                let names: Vec<&str> = downloads
                    .jobs
                    .iter()
                    .map(|job| job.token.as_str())
                    .collect();
                ui::ohai(&format!("Fetching downloads for: {}", names.join(", ")));
            }
            let bars = std::sync::Arc::new(ferment_core::progress::Bars::start());
            ferment_core::runtime()?.block_on(downloads.fetch(&config, bars))?;
        }
        let mut fetched = downloads.results.into_iter();

        let index = ctx.index()?;
        let meta = Meta {
            homebrew_version: index.meta.homebrew_version.clone(),
            tap_git_head: Some(index.meta.cask_tap_git_head.clone())
                .filter(|head| !head.is_empty()),
            source_path: ferment_core::index::jws_path(
                &config.paths.api_cache(),
                &config.platform.bottle_tag(),
            ),
        };
        let mut caveats: Vec<(String, String)> = Vec::new();
        for (item, job) in planned.iter().zip(jobs) {
            let token = &item.prepared.token;
            let download = match job {
                Ok(_) => fetched
                    .next()
                    .unwrap_or_else(|| Err(anyhow::anyhow!("the download of {token} did not run"))),
                Err(error) => Err(error),
            };
            let download = match download {
                Ok(download) => download,
                Err(error) => {
                    ui::error(&format!("{error:#}"));
                    code = 1;
                    continue;
                }
            };
            // A `version :latest` cask is current when the new download has the
            // sha256 recorded at its install.
            if item.action == Action::Upgrade && item.prepared.version() == "latest" {
                let recorded = std::fs::read_to_string(
                    state::metadata_dir(&paths, token).join("LATEST_DOWNLOAD_SHA256"),
                )
                .unwrap_or_default();
                if recorded.trim() == download.sha256 {
                    ui::warn(&format!(
                        "Not upgrading {token}, the latest version is already installed"
                    ));
                    continue;
                }
            }
            if item.action == Action::Upgrade && mode == Mode::Upgrade {
                ui::ohai(&format!("Upgrading {token}"));
                ui::say(format_args!(
                    "  {} -> {}",
                    item.from.as_deref().unwrap_or(""),
                    item.prepared.version()
                ));
            }
            match installer::install(
                &config,
                &item.prepared,
                &download,
                item.action,
                &cask_options,
                &meta,
                item.on_request,
            ) {
                Ok(()) => {
                    if let Some(text) = item.prepared.caveats() {
                        caveats.push((token.clone(), text));
                    }
                }
                Err(error) => {
                    ui::error(&format!("{token}: {error:#}"));
                    code = 1;
                }
            }
        }
        if !caveats.is_empty() {
            ui::ohai("Caveats");
            for (token, text) in caveats {
                ui::ohai(&token);
                ui::put(format_args!("{text}"));
                if !text.ends_with('\n') {
                    ui::say(format_args!(""));
                }
            }
        }
        Ok(code)
    }
}

pub fn uninstall(
    ctx: &mut Ctx,
    tokens: &[String],
    force: bool,
    zap: bool,
    dry_run: bool,
) -> Result<u8> {
    let mut options = env_options()?;
    options.force = force;
    options.dry_run = dry_run;
    let config = ctx.config.clone();
    let mut code = 0;
    for token in tokens {
        let token = token.strip_prefix("homebrew/cask/").unwrap_or(token);
        // An installed cask under an old token keeps its Caskroom name.
        let token = if config.paths.caskroom.join(token).exists() {
            token.to_owned()
        } else {
            let index = ctx.index()?;
            index
                .resolve_cask(token)
                .map_or_else(|| token.to_owned(), |id| index.cask_token(id).to_owned())
        };
        // Without a receipt, fall back to the current API record's artifacts.
        let fallback = if state::read_receipt(&config.paths, &token).is_none() {
            ctx.index().ok().and_then(|index| {
                let id = index.resolve_cask(&token)?;
                let json = index.cask_json(id).ok()?;
                Prepared::new(&config, &token, &json, &options)
                    .ok()
                    .map(|prepared| prepared.artifacts)
            })
        } else {
            None
        };
        if let Err(error) = installer::uninstall(&config, &token, &options, zap, fallback) {
            ui::error(&format!("{error:#}"));
            code = 1;
        }
    }
    Ok(code)
}

/// Outdated casks with their installed and current versions (pinned ones
/// included), for `fm outdated --cask`.
pub fn outdated(
    ctx: &mut Ctx,
    tokens: Option<&[String]>,
    greedy: bool,
    greedy_latest: bool,
    greedy_auto: bool,
) -> Result<Vec<OutdatedCask>> {
    let config = ctx.config.clone();
    let index = ctx.index()?;
    Ok(installer::outdated(
        &config,
        index,
        tokens,
        Greedy {
            all: greedy,
            latest: greedy_latest,
            auto_updates: greedy_auto,
        },
    ))
}

/// Outdated, unpinned cask tokens for `fm upgrade` without names.
pub fn outdated_tokens(
    ctx: &mut Ctx,
    greedy: bool,
    greedy_latest: bool,
    greedy_auto: bool,
) -> Result<Vec<String>> {
    let paths = ctx.config.paths.clone();
    Ok(outdated(ctx, None, greedy, greedy_latest, greedy_auto)?
        .into_iter()
        .filter(|cask| !state::is_pinned(&paths, &cask.token))
        .map(|cask| cask.install_name)
        .collect())
}
