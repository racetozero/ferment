//! Plan and run formula installs, reinstalls and upgrades from bottles.
//!
//! The plan is computed from the index tables alone. Execution downloads and
//! unpacks every bottle of the plan concurrently, relocates the kegs in
//! parallel, then pours, links and records them in dependency order so the
//! prefix never holds a keg whose dependencies are missing.

use crate::api::FormulaRecord;
use crate::cellar::{self, Keg};
use crate::config::Config;
use crate::download::{self, BottleJob};
use crate::index::{FormulaId, Index, formula_flags};
use crate::link::{self, LinkOptions};
use crate::query::installed::Rack;
use crate::receipt::{self, DepEntry, ReceiptInput};
use crate::relocate::{self, KegRelocation};
use crate::ui;
use crate::version::compare_pkg_versions;
use anyhow::{Context as _, Result, anyhow, bail};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default)]
pub struct InstallOptions {
    pub force: bool,
    pub dry_run: bool,
    pub ignore_dependencies: bool,
    pub only_dependencies: bool,
    pub skip_link: bool,
    pub skip_post_install: bool,
    pub overwrite: bool,
    pub as_dependency: bool,
    pub verbose: bool,
    pub quiet: bool,
    /// Print per-phase timings to standard error (`--debug`).
    pub timings: bool,
    /// Installing the dependencies of another package: an up-to-date
    /// dependency is not reported, as brew does not report it.
    pub for_dependent: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Install,
    Reinstall,
    Upgrade,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Install,
    /// Replace an older version.
    Upgrade {
        from: String,
    },
    /// Pour the same version again.
    Reinstall,
}

/// One formula the plan will pour.
#[derive(Debug, Clone)]
pub struct Step {
    pub id: FormulaId,
    pub name: String,
    pub pkg_version: String,
    pub action: Action,
    /// The receipt's `installed_on_request`.
    pub on_request: bool,
    /// Requested by name (prints caveats, gets the summary heading).
    pub named: bool,
    /// For dependencies: the named formula that pulled it in.
    pub dependent_of: Option<String>,
}

/// Named formulae that need nothing (already installed and current).
#[derive(Debug, Default)]
pub struct Plan {
    pub steps: Vec<Step>,
    pub up_to_date: Vec<(String, String)>,
}

/// Depth-first post-order expansion of runtime dependencies (leaves first),
/// skipping build, test and optional edges like a bottle install does.
pub fn runtime_closure(index: &Index, root: FormulaId) -> Result<Vec<(FormulaId, bool)>> {
    let mut order = Vec::new();
    let mut seen = HashSet::new();
    let mut on_stack = HashSet::new();
    fn visit(
        index: &Index,
        id: FormulaId,
        direct_of_root: &HashSet<FormulaId>,
        seen: &mut HashSet<FormulaId>,
        on_stack: &mut HashSet<FormulaId>,
        order: &mut Vec<(FormulaId, bool)>,
        is_root: bool,
    ) -> Result<()> {
        if !on_stack.insert(id) {
            return Ok(());
        }
        for edge in index.formula_deps(id) {
            if !edge.tags.is_runtime() {
                continue;
            }
            let Some(dep) = edge.id else {
                bail!(
                    "{} depends on {}, which is not in homebrew/core. Tap it with `fm tap <user>/<repo>` and install the formula by its full name",
                    index.formula_name(id),
                    edge.name
                );
            };
            if !seen.contains(&dep) {
                visit(index, dep, direct_of_root, seen, on_stack, order, false)?;
            }
        }
        on_stack.remove(&id);
        if !is_root && seen.insert(id) {
            order.push((id, direct_of_root.contains(&id)));
        }
        Ok(())
    }
    let direct: HashSet<FormulaId> = index
        .formula_deps(root)
        .filter(|edge| edge.tags.is_runtime())
        .filter_map(|edge| edge.id)
        .collect();
    visit(
        index,
        root,
        &direct,
        &mut seen,
        &mut on_stack,
        &mut order,
        true,
    )?;
    Ok(order)
}

/// The newest installed keg version of `name`, if any.
fn installed_version(config: &Config, name: &str) -> Option<String> {
    cellar::kegs(&config.paths, name)
        .last()
        .map(|keg| keg.version.clone())
}

/// Resolve names and build the plan.
pub fn plan(
    config: &Config,
    index: &Index,
    names: &[String],
    mode: Mode,
    options: &InstallOptions,
) -> Result<Plan> {
    let mut plan = Plan::default();
    let mut planned: HashSet<FormulaId> = HashSet::new();
    let mut targets = Vec::new();
    for name in names {
        let id = index.resolve_formula(name).ok_or_else(|| {
            anyhow!("No available formula with the name \"{name}\".\nSearch for it with `fm search {name}`, or check the spelling")
        })?;
        let short = name
            .trim_start_matches("homebrew/core/")
            .to_ascii_lowercase();
        if index.formula_rename(&short).is_some() {
            let canonical = index.formula_name(id);
            ui::warn(&format!("Formula {name} was renamed to {canonical}."));
        }
        targets.push(id);
    }

    for &id in &targets {
        let name = index.formula_name(id).to_owned();
        let latest = index.formula_pkg_version(id);
        let flags = index.formula_flags(id);
        if flags & formula_flags::DISABLED != 0 && !options.force {
            let record = index.formula_record(id)?;
            let because = record
                .disable_args
                .as_ref()
                .and_then(|args| args.get(":because"))
                .and_then(|because| because.as_str())
                .unwrap_or("it was disabled upstream")
                .trim_start_matches(':')
                .replace('_', " ");
            bail!(
                "{name} has been disabled because it {because}!\nUse --force to install it anyway"
            );
        }
        if flags & formula_flags::HAS_BOTTLE == 0 {
            bail!(
                "{name}: no bottle available!\nThis version of ferment installs bottles only; building from source is not implemented yet. Update with `fm self-update` and try again later"
            );
        }
        if flags & formula_flags::DEPRECATED != 0 {
            ui::warn(&format!("{name} has been deprecated."));
        }

        let installed = installed_version(config, &name);
        let action = match (&installed, mode) {
            (Some(current), Mode::Reinstall) if *current == latest => Action::Reinstall,
            (Some(current), _) if *current == latest => {
                // brew marks an explicitly requested dependency as on request.
                if mode == Mode::Install && !options.as_dependency && !options.dry_run {
                    let keg = Keg::new(&config.paths, &name, current);
                    if keg.receipt().is_some_and(|receipt| !receipt.on_request()) {
                        let _ = cellar::Receipt::set_on_request(&keg.receipt_path(), true);
                    }
                }
                plan.up_to_date.push((name.clone(), latest.clone()));
                continue;
            }
            (Some(current), _) if compare_pkg_versions(current, &latest) == Ordering::Greater => {
                plan.up_to_date.push((name.clone(), current.clone()));
                continue;
            }
            (Some(current), _) => {
                if cellar::pinned_version(&config.paths, &name).is_some() {
                    bail!("{name} is pinned at {current}. Run `fm unpin {name}` to upgrade it");
                }
                if mode == Mode::Install {
                    ui::warn(&format!(
                        "{name} {current} is already installed but outdated (so it will be upgraded)."
                    ));
                }
                Action::Upgrade {
                    from: current.clone(),
                }
            }
            (None, _) => Action::Install,
        };

        if !options.ignore_dependencies {
            for (dep, _) in runtime_closure(index, id)? {
                if !planned.insert(dep) {
                    continue;
                }
                let dep_name = index.formula_name(dep).to_owned();
                let dep_latest = index.formula_pkg_version(dep);
                let dep_action = match installed_version(config, &dep_name) {
                    None => Action::Install,
                    Some(current)
                        if compare_pkg_versions(&current, &dep_latest) != Ordering::Less =>
                    {
                        // Installed and current; make sure it is usable.
                        if !options.dry_run
                            && cellar::opt_version(&config.paths, &dep_name).is_none()
                        {
                            let keg = Keg::new(&config.paths, &dep_name, &current);
                            link::optlink(&config.paths, &keg, &[])?;
                        }
                        continue;
                    }
                    Some(current) if cellar::pinned_version(&config.paths, &dep_name).is_some() => {
                        ui::warn(&format!(
                            "{dep_name} {current} is pinned and outdated; keeping it."
                        ));
                        continue;
                    }
                    Some(current) => Action::Upgrade { from: current },
                };
                if index.formula_flags(dep) & formula_flags::HAS_BOTTLE == 0 {
                    bail!(
                        "{dep_name} (a dependency of {name}): no bottle available! ferment installs bottles only"
                    );
                }
                let keep_request = match &dep_action {
                    Action::Install => false,
                    _ => installed_version(config, &dep_name)
                        .and_then(|version| Keg::new(&config.paths, &dep_name, &version).receipt())
                        .is_some_and(|receipt| receipt.on_request()),
                };
                plan.steps.push(Step {
                    id: dep,
                    name: dep_name,
                    pkg_version: dep_latest,
                    action: dep_action,
                    on_request: keep_request,
                    named: false,
                    dependent_of: Some(name.clone()),
                });
            }
        }
        if options.only_dependencies {
            continue;
        }
        // A named formula that another named formula already planned as a
        // dependency is still named; one that was planned but skipped (up to
        // date as a dependency) still gets its own reinstall or upgrade.
        planned.insert(id);
        if let Some(step) = plan.steps.iter_mut().find(|step| step.id == id) {
            step.named = true;
            step.on_request = !options.as_dependency;
            step.dependent_of = None;
            continue;
        }
        plan.steps.push(Step {
            id,
            name,
            pkg_version: latest,
            action,
            on_request: !options.as_dependency,
            named: true,
            dependent_of: None,
        });
    }
    // A named formula may also be a dependency of an earlier one.
    for step in &mut plan.steps {
        if targets.contains(&step.id) {
            step.named = true;
            step.on_request = !options.as_dependency;
            step.dependent_of = None;
        }
    }
    Ok(plan)
}

/// The bottle download job for one formula.
pub fn bottle_job(
    config: &Config,
    index: &Index,
    id: FormulaId,
    record: &FormulaRecord,
) -> Result<BottleJob> {
    let name = index.formula_name(id).to_owned();
    let sha256 = record
        .bottle_checksum
        .clone()
        .ok_or_else(|| anyhow!("{name}: no bottle available"))?;
    let pkg_version = record.pkg_version();
    let tag = record
        .bottle_tag
        .as_deref()
        .map(|tag| tag.trim_start_matches(':').to_owned())
        .unwrap_or_else(|| config.platform.bottle_tag());
    let rebuild = if record.bottle_rebuild > 0 {
        format!(".{}", record.bottle_rebuild)
    } else {
        String::new()
    };
    let file_name = format!("{name}--{pkg_version}.{tag}.bottle{rebuild}.tar.gz");
    let image = download::image_name(&name);
    let version_rebuild = if record.bottle_rebuild > 0 {
        format!("{pkg_version}-{}", record.bottle_rebuild)
    } else {
        pkg_version.clone()
    };
    let manifest = record
        .bottle_manifest_checksum
        .as_ref()
        .map(|manifest_sha| download::Manifest {
            urls: download::registry_urls(&format!("{image}/manifests/sha256:{manifest_sha}")),
            sha256: manifest_sha.clone(),
            file_name: format!("{name}-{version_rebuild}.bottle_manifest.json"),
        });
    Ok(BottleJob {
        name: name.clone(),
        pkg_version,
        urls: download::registry_urls(&format!("{image}/blobs/sha256:{sha256}")),
        sha256,
        manifest,
        verify: crate::attestation::enabled(),
        file_name,
        extra_needles: foreign_build_prefix(config, &name, record.bottle_cellar.as_deref())?
            .into_iter()
            .collect(),
        store_key: None,
    })
}

/// brew's `BottleSpecification#skip_relocation?`: an `:any_skip_relocation`
/// bottle needs no Mach-O/ELF rewriting. On Linux brew trusts that only when
/// the bottle's tab says Homebrew 5.1.15 or newer built it (older versions
/// wrote wrong cellars), so without a tab every Linux bottle is relocated.
pub(crate) fn skips_linkage(
    config: &Config,
    cellar: Option<&str>,
    tab: Option<&serde_json::Value>,
) -> bool {
    let any_skip = cellar.is_none_or(|cellar| cellar == ":any_skip_relocation");
    if config.platform.is_macos() || !any_skip {
        return any_skip;
    }
    tab.and_then(|tab| tab.get("homebrew_version"))
        .and_then(serde_json::Value::as_str)
        .is_some_and(|version| {
            crate::version::Version::new(version)
                .compare(&crate::version::Version::new("5.1.15"))
                .is_ge()
        })
}

/// The prefix a bottle was built for, when its cellar is a path other than
/// ours (`/home/linuxbrew/.linuxbrew/Cellar` poured into another prefix).
/// Fails when our prefix is longer, because binaries cannot grow.
pub(crate) fn foreign_build_prefix(
    config: &Config,
    name: &str,
    cellar: Option<&str>,
) -> Result<Option<String>> {
    let Some(cellar) = cellar.filter(|cellar| cellar.starts_with('/')) else {
        return Ok(None);
    };
    if Path::new(cellar) == config.paths.cellar {
        return Ok(None);
    }
    let built_prefix = Path::new(cellar)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ours = config.paths.prefix.to_string_lossy();
    if ours.len() > built_prefix.len() {
        bail!(
            "{name}'s bottle was built for {cellar} and cannot be relocated to the longer prefix {ours}.\nInstall into {built_prefix} (the default prefix) with FERMENT_PREFIX unset"
        );
    }
    Ok(Some(built_prefix))
}

/// Replacement pairs for relocation, and the bottle's build prefix with ours
/// when the bottle was built for another prefix.
/// What one formula of the plan needs from planning to pouring, worked
/// out once.
struct Work {
    record: FormulaRecord,
    /// The runtime dependency closure, with whether each is declared
    /// directly: for relocation, the failed-dependency check and the receipt.
    deps: Vec<(FormulaId, bool)>,
    /// Relocation replacements, and the prefix a foreign bottle was built for.
    pairs: Vec<(String, String)>,
    build_prefix: Option<(String, String)>,
}

/// Paths the unpacker reports are relative to the staging root
/// (`<name>/<version>/bin/x`); relocation wants them keg-relative.
pub(crate) fn keg_relative(candidates: &[PathBuf]) -> Vec<PathBuf> {
    candidates
        .iter()
        .filter_map(|path| {
            let mut components = path.components();
            components.next()?;
            components.next()?;
            Some(components.as_path().to_path_buf())
        })
        .filter(|path| !path.as_os_str().is_empty())
        .collect()
}

/// brew's keg-only caveat text.
fn keg_only_caveat(config: &Config, name: &str, record: &FormulaRecord) -> Option<String> {
    let reason = record.keg_only_reason()?;
    let prefix = config.paths.prefix.display();
    let opt = config.paths.opt().join(name);
    let mut text = format!(
        "{name} is keg-only because {}.\nIt is not symlinked into {prefix} by default.\n",
        reason.trim_end_matches('.')
    );
    if opt.join("bin").is_dir() || opt.join("sbin").is_dir() {
        let shell_rc = match std::env::var("SHELL")
            .unwrap_or_default()
            .rsplit('/')
            .next()
        {
            Some("bash") => "~/.bash_profile",
            Some("fish") => "~/.config/fish/config.fish",
            _ => "~/.zshrc",
        };
        text.push_str(&format!(
            "\nTo put {name} first in your PATH, run:\n  echo 'export PATH=\"{}/bin:$PATH\"' >> {shell_rc}\n",
            opt.display()
        ));
    }
    if opt.join("lib").is_dir() || opt.join("include").is_dir() {
        text.push_str(&format!("\nIf compilers cannot find {name}, set:\n"));
        if opt.join("lib").is_dir() {
            text.push_str(&format!("  export LDFLAGS=\"-L{}/lib\"\n", opt.display()));
        }
        if opt.join("include").is_dir() {
            text.push_str(&format!(
                "  export CPPFLAGS=\"-I{}/include\"\n",
                opt.display()
            ));
        }
    }
    if opt.join("lib/pkgconfig").is_dir() {
        text.push_str(&format!(
            "\nIf `pkgconf` cannot find {name}, set:\n  export PKG_CONFIG_PATH=\"{}/lib/pkgconfig\"\n",
            opt.display()
        ));
    }
    Some(text)
}

/// Collected output printed after all formulae are done.
#[derive(Default)]
pub struct Outcome {
    pub installed: Vec<String>,
    pub caveats: Vec<(String, String)>,
    pub failures: Vec<(String, anyhow::Error)>,
}

/// Download, pour, link and record every step of the plan. The queued casks
/// are downloaded in the same batch, unless the plan has no steps.
pub fn execute(
    config: &Config,
    index: &Index,
    plan: &Plan,
    options: &InstallOptions,
    casks: &mut crate::cask::fetch::Queue,
) -> Result<Outcome> {
    let mut outcome = Outcome::default();
    if plan.steps.is_empty() {
        return Ok(outcome);
    }
    let mut work: Vec<Work> = Vec::with_capacity(plan.steps.len());
    let mut jobs: Vec<BottleJob> = Vec::with_capacity(plan.steps.len());
    for step in &plan.steps {
        let record = index.formula_record(step.id)?;
        let mut job = bottle_job(config, index, step.id, &record)?;
        let deps = runtime_closure(index, step.id)?;
        let names: Vec<String> = deps
            .iter()
            .map(|(id, _)| index.formula_name(*id).to_owned())
            .collect();
        // What relocation will replace. Known before downloading, so a keg
        // store entry relocated the same way can be found.
        let pairs = relocate::replacements(config, &names);
        // `bottle_job` found the foreign build prefix (and refused one that
        // is too long for this prefix).
        let build_prefix = job.extra_needles.first().map(|built| {
            (
                built.clone(),
                config.paths.prefix.to_string_lossy().into_owned(),
            )
        });
        job.store_key = Some(crate::keg_store::key(
            &job.sha256,
            &pairs,
            build_prefix.as_ref(),
        ));
        jobs.push(job);
        work.push(Work {
            record,
            deps,
            pairs,
            build_prefix,
        });
    }

    if !options.quiet {
        let names: Vec<&str> = plan
            .steps
            .iter()
            .map(|step| step.name.as_str())
            .chain(casks.jobs.iter().map(|job| job.token.as_str()))
            .collect();
        ui::ohai_download(&format!("Fetching downloads for: {}", names.join(", ")));
    }
    let staging = staging_root(&config.paths).join(format!("ferment-{}", std::process::id()));
    std::fs::create_dir_all(&staging).with_context(|| {
        format!(
            "create the staging directory {}. Check that you own {}",
            staging.display(),
            config.paths.prefix.display()
        )
    })?;
    let cleanup_staging = StagingGuard(staging.clone());

    let started = std::time::Instant::now();
    let timing = |phase: &str| {
        if options.timings {
            // Peak RSS so far, where the kernel reports it (Linux `VmHWM`).
            let peak = std::fs::read_to_string("/proc/self/status")
                .ok()
                .and_then(|status| {
                    status
                        .lines()
                        .find_map(|line| line.strip_prefix("VmHWM:"))
                        .map(|value| format!(", peak RSS {}", value.trim()))
                })
                .unwrap_or_default();
            eprintln!("==> {phase}: {:.1?}{peak}", started.elapsed());
        }
    };
    timing("planned");
    let quiet = options.quiet;
    let results =
        download::fetch_all_cached_first(config, jobs.clone(), &staging, casks, |job, result| {
            if quiet {
                return;
            }
            match result {
                Ok(staged) => {
                    let size = std::fs::metadata(&staged.cache_path)
                        .map(|meta| meta.len())
                        .unwrap_or(0);
                    let mark = if ui::emoji() { "✔︎" } else { "==>" };
                    crate::ui::say_download(format_args!(
                        "{mark} Bottle {} ({})",
                        job.name,
                        cellar::disk_size(size)
                    ));
                }
                Err(error) => ui::error(&format!("{}: {error:#}", job.name)),
            }
        })?;
    timing("downloaded and unpacked");

    // `<prefix>/lib/ld.so` must exist before relocation: the ELF relocator
    // uses it as the interpreter only when it is present (as brew does), so
    // a first install into a fresh Linux prefix would otherwise keep the
    // system loader.
    linux_global_setup(config)?;
    // Relocate every successfully staged keg in parallel, then keep a clone
    // of it in the keg store. Kegs cloned from the store are already done.
    let relocated: Vec<Result<(download::Staged, Vec<String>)>> = {
        use rayon::prelude::*;
        results
            .into_par_iter()
            .zip(work.par_iter())
            .zip(jobs.par_iter())
            .map(|((staged, work), job)| {
                let staged = staged?;
                let unpacked = match &staged.source {
                    download::Source::Store { changed } => {
                        let changed = changed.clone();
                        return Ok((staged, changed));
                    }
                    download::Source::Unpacked(unpacked) => unpacked,
                };
                let candidates = keg_relative(&unpacked.candidates);
                let skip_linkage = skips_linkage(
                    config,
                    work.record.bottle_cellar.as_deref(),
                    staged.tab.as_ref(),
                );
                let changed = relocate::relocate(
                    config,
                    &KegRelocation {
                        keg: &staged.keg_dir,
                        name: &job.name,
                        candidates: &candidates,
                        pairs: &work.pairs,
                        skip_linkage,
                        build_prefix: work.build_prefix.clone(),
                    },
                )?;
                // Unpacked paths start with `<name>/<version>/`.
                let in_keg = |path: &Path| {
                    path.components()
                        .skip(2)
                        .collect::<PathBuf>()
                        .to_string_lossy()
                        .into_owned()
                };
                let sidecar = crate::keg_store::Sidecar {
                    changed: changed.clone(),
                    hard_links: unpacked
                        .hard_links
                        .iter()
                        .map(|(first, other)| (in_keg(first), in_keg(other)))
                        .collect(),
                };
                if let Some(key) = &job.store_key
                    && let Err(error) =
                        crate::keg_store::publish(config, key, &staged.keg_dir, &sidecar)
                    && options.timings
                {
                    ui::warn(&format!("keg store: {error:#}"));
                }
                Ok((staged, changed))
            })
            .collect()
    };

    timing("relocated");
    let mut failed: HashSet<String> = HashSet::new();
    let mut announced_deps: HashSet<String> = HashSet::new();
    for (((step, work), job), result) in plan.steps.iter().zip(&work).zip(&jobs).zip(relocated) {
        let record = &work.record;
        let (staged, changed) = match result {
            Ok(done) => done,
            Err(error) => {
                failed.insert(step.name.clone());
                outcome.failures.push((step.name.clone(), error));
                continue;
            }
        };
        if let Some(missing) = work
            .deps
            .iter()
            .map(|(id, _)| index.formula_name(*id))
            .find(|dep| failed.contains(*dep))
        {
            failed.insert(step.name.clone());
            outcome.failures.push((
                step.name.clone(),
                anyhow!("its dependency {missing} failed to install"),
            ));
            continue;
        }
        if !options.quiet {
            if let Some(parent) = &step.dependent_of {
                if announced_deps.insert(parent.clone()) {
                    let deps: Vec<&str> = plan
                        .steps
                        .iter()
                        .filter(|other| other.dependent_of.as_deref() == Some(parent.as_str()))
                        .map(|other| other.name.as_str())
                        .collect();
                    ui::oh1(&format!(
                        "Installing dependencies for {parent}: {}",
                        deps.join(", ")
                    ));
                }
                match &step.action {
                    Action::Upgrade { from } => ui::oh1(&format!(
                        "Upgrading {parent} dependency: {} ({from} -> {})",
                        step.name, step.pkg_version
                    )),
                    _ => ui::oh1(&format!(
                        "Installing {parent} dependency: {} ({})",
                        step.name, step.pkg_version
                    )),
                }
            } else if announced_deps.contains(&step.name)
                || plan
                    .steps
                    .iter()
                    .any(|s| s.dependent_of.as_deref() == Some(step.name.as_str()))
            {
                ui::oh1(&format!("Installing {}", step.name));
            }
            if let Action::Upgrade { from } = &step.action
                && step.named
            {
                ui::ohai(&format!(
                    "Upgrading {} {from} -> {}",
                    step.name, step.pkg_version
                ));
            }
            ui::ohai(&format!("Pouring {}", job.file_name));
        }
        let _lock = match package_lock(config, &step.name, "formula") {
            Ok(lock) => lock,
            Err(error) => {
                failed.insert(step.name.clone());
                outcome.failures.push((step.name.clone(), error));
                continue;
            }
        };
        let pour_started = std::time::Instant::now();
        let poured = pour_step(config, index, step, work, staged, changed, options);
        if options.timings {
            eprintln!("    pour {}: {:.1?}", step.name, pour_started.elapsed());
        }
        match poured {
            Ok(keg) => {
                if !options.quiet {
                    let badge = if ui::emoji() { "🍺  " } else { "" };
                    let shown = std::fs::canonicalize(&keg.path).unwrap_or(keg.path.clone());
                    crate::ui::say(format_args!(
                        "{badge}{}: {}",
                        shown.display(),
                        cellar::abv(&keg.path)
                    ));
                }
                if step.named {
                    let mut text = record
                        .caveats
                        .as_deref()
                        .map(|caveats| crate::api::expand_placeholders(caveats, &config.paths))
                        .unwrap_or_default();
                    if record.is_keg_only_on(&config.platform)
                        && let Some(keg_only) = keg_only_caveat(config, &step.name, record)
                    {
                        if !text.is_empty() && !text.ends_with('\n') {
                            text.push('\n');
                        }
                        if !text.is_empty() {
                            text.push('\n');
                        }
                        text.push_str(&keg_only);
                    }
                    if !text.trim().is_empty() {
                        outcome.caveats.push((step.name.clone(), text));
                    }
                }
                outcome.installed.push(step.name.clone());
            }
            Err(error) => {
                failed.insert(step.name.clone());
                outcome.failures.push((step.name.clone(), error));
            }
        }
    }
    drop(cleanup_staging);
    linux_global_setup(config)?;
    timing("poured and linked");
    Ok(outcome)
}

/// Where installs stage kegs: `var/homebrew/tmp/.cellar`, next to the
/// Cellar. Every ferment entry is named `ferment-[old-|fetch-]<pid>...`.
pub fn staging_root(paths: &crate::config::Paths) -> PathBuf {
    paths.prefix.join("var/homebrew/tmp/.cellar")
}

/// Staging entries whose process has exited, so removing them cannot break
/// an install that runs in another terminal.
pub fn stale_staging(paths: &crate::config::Paths) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(staging_root(paths)) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(rest) = name.strip_prefix("ferment-") else {
                return false;
            };
            let rest = rest
                .strip_prefix("old-")
                .or_else(|| rest.strip_prefix("fetch-"))
                .unwrap_or(rest);
            !process_alive(rest)
        })
        .map(|entry| entry.path())
        .collect()
}

/// Whether the process whose id starts `text` (as in `<pid>-...`) still
/// runs. Temporary files carry their writer's id, so cleanup never removes
/// those of an install that runs in another terminal.
pub fn process_alive(text: &str) -> bool {
    let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
    digits
        .parse::<i32>()
        .ok()
        .and_then(rustix::process::Pid::from_raw)
        .is_some_and(|pid| rustix::process::test_kill_process(pid).is_ok())
}

/// `<locks>/<name>.<kind>.lock` (`formula` as in brew, or `cask`), held
/// while the package changes. An error means another brew or fm process is
/// installing it; a lock file that cannot be created is not an error.
pub fn package_lock(config: &Config, name: &str, kind: &str) -> Result<Option<std::fs::File>> {
    let lock_dir = config.paths.locks();
    let _ = std::fs::create_dir_all(&lock_dir);
    // Don't truncate any existing lock or follow a link while opening it.
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
    let path = lock_dir.join(format!("{name}.{kind}.lock"));
    for attempt in 0..20 {
        // A forked child can hold the lock briefly until it execs.
        if attempt != 0 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let Ok(file) = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)
        else {
            return Ok(None);
        };
        let held = file.metadata()?;
        if !held.is_file() {
            return Ok(None);
        }
        // A previous holder can unlink the lock while we wait. A lock
        // on the displaced inode wouldn't exclude the next writer.
        if file.try_lock().is_ok()
            && path
                .symlink_metadata()
                .is_ok_and(|m| (m.dev(), m.ino()) == (held.dev(), held.ino()))
        {
            return Ok(Some(file));
        }
    }
    bail!(
        "another brew or fm process is installing {name} right now. Wait for it to finish, then try again"
    )
}

/// Removes the staging directory when dropped, whatever happens.
struct StagingGuard(PathBuf);
impl Drop for StagingGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Move the staged keg into the Cellar, write its receipt, link it and run
/// its post-install steps.
fn pour_step(
    config: &Config,
    index: &Index,
    step: &Step,
    work: &Work,
    staged: download::Staged,
    changed: Vec<String>,
    options: &InstallOptions,
) -> Result<Keg> {
    let record = &work.record;
    let paths = &config.paths;
    let keg = Keg::new(paths, &step.name, &step.pkg_version);
    let previous = cellar::current_keg(paths, &step.name);
    let had_opt_link = cellar::opt_version(paths, &step.name).is_some();
    // From the unlink to the end, Ctrl-C waits: stopping halfway would leave
    // the formula unlinked, or only in the staging folder.
    let _deferred = crate::interrupt::defer();

    // Unlink whichever version is linked now; relink it if pouring fails.
    let previously_linked = cellar::linked_version(paths, &step.name)
        .map(|version| Keg::new(paths, &step.name, &version));
    if let Some(old) = &previously_linked {
        link::unlink(paths, old, false)?;
    }
    let aside = staging_root(paths).join(format!(
        "ferment-old-{}-{}-{}",
        std::process::id(),
        step.name,
        step.pkg_version
    ));
    if keg.path.exists() {
        let _ = std::fs::remove_dir_all(&aside);
        if let Err(error) = std::fs::rename(&keg.path, &aside) {
            if let Some(old) = &previously_linked {
                let _ = link::link(paths, old, LinkOptions::default());
            }
            return Err(error)
                .with_context(|| format!("move the old keg {} aside", keg.path.display()));
        }
    }
    let result = (|| -> Result<()> {
        std::fs::create_dir_all(paths.cellar.join(&step.name))
            .with_context(|| format!("create {}", paths.cellar.join(&step.name).display()))?;
        // The receipt goes in first, so a keg in the Cellar always has one.
        let deps: Vec<DepEntry> = work
            .deps
            .iter()
            .map(|&(id, declared_directly)| DepEntry {
                id,
                declared_directly,
            })
            .collect();
        let receipt = receipt::build(
            config,
            index,
            &ReceiptInput {
                record,
                tab: staged.tab.as_ref(),
                on_request: step.on_request,
                changed_files: changed,
                runtime_dependencies: &deps,
            },
        );
        receipt::write(&staged.keg_dir, &receipt)?;
        std::fs::rename(&staged.keg_dir, &keg.path).with_context(|| {
            format!(
                "move {} into {}",
                staged.keg_dir.display(),
                keg.path.display()
            )
        })?;
        install_etc_var(config, &keg)?;
        if record.service_run_args.is_some()
            || record.service_run_kwargs.is_some()
            || record.service_name_args.is_some()
        {
            crate::services::write_keg_service_files(config, &keg.path, &step.name, record)?;
        }
        link::optlink(paths, &keg, &record.aliases)?;
        // An installed formula stays linked or unlinked, as the user left it.
        // One without its opt link was never fully installed: use the default.
        let link = previously_linked.is_some()
            || (!had_opt_link && !record.is_keg_only_on(&config.platform));
        if !options.skip_link
            && link
            && let Err(error) = link::link(
                paths,
                &keg,
                LinkOptions {
                    overwrite: options.overwrite,
                    dry_run: false,
                },
            )
        {
            ui::error(&format!(
                "The `fm link` step did not complete successfully\nThe formula built, but is not symlinked into {}\n{error:#}",
                paths.prefix.display()
            ));
        }
        if !options.skip_post_install
            && !record.post_install_steps.is_empty()
            && let Err(error) = crate::post_install::run(config, &keg, record)
        {
            ui::warn(&format!(
                "The post-install step did not complete successfully\n{error:#}\nYou can try again using:\n  fm postinstall {}",
                step.name
            ));
        }
        Ok(())
    })();
    match result {
        Ok(()) => {
            let _ = std::fs::remove_dir_all(&aside);
            // An upgrade removes the replaced version, as brew's install cleanup does.
            if let Action::Upgrade { from } = &step.action
                && std::env::var_os("HOMEBREW_NO_INSTALL_CLEANUP").is_none()
                && cellar::pinned_version(paths, &step.name).is_none()
            {
                let old = Keg::new(paths, &step.name, from);
                if old.path != keg.path && old.path.exists() {
                    let _ = link::unlink(paths, &old, false);
                    let _ = make_writable_and_remove(&old.path);
                }
            }
            Ok(keg)
        }
        Err(error) => {
            let _ = make_writable_and_remove(&keg.path);
            if aside.exists() {
                let _ = std::fs::rename(&aside, &keg.path);
            }
            // Restore the links as they were: a keg-only or unlinked keg
            // gets its opt link back, but is not linked into the prefix.
            if let Some(old) = &previously_linked {
                let _ = link::link(paths, old, LinkOptions::default());
            }
            if let Some(old) = previously_linked.or(previous) {
                let _ = link::optlink(paths, &old, &[]);
            }
            Err(error)
        }
    }
}

/// Remove a directory tree even when it contains read-only directories.
pub fn make_writable_and_remove(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
            use std::os::unix::fs::PermissionsExt as _;
            let mut stack = vec![path.to_path_buf()];
            while let Some(dir) = stack.pop() {
                if let Ok(meta) = std::fs::symlink_metadata(&dir)
                    && meta.is_dir()
                {
                    let mut permissions = meta.permissions();
                    permissions.set_mode(permissions.mode() | 0o700);
                    let _ = std::fs::set_permissions(&dir, permissions);
                    if let Ok(entries) = std::fs::read_dir(&dir) {
                        stack.extend(entries.flatten().map(|entry| entry.path()));
                    }
                }
            }
            std::fs::remove_dir_all(path)
        }
        Err(error) => Err(error),
    }
}

/// Copy `<keg>/.bottle/{etc,var}` into the prefix. An existing file that
/// differs is kept and the new default is written next to it as `.default`.
pub(crate) fn install_etc_var(config: &Config, keg: &Keg) -> Result<()> {
    for top in ["etc", "var"] {
        let source_root = keg.path.join(".bottle").join(top);
        if !source_root.is_dir() {
            continue;
        }
        let target_root = config.paths.prefix.join(top);
        let mut stack = vec![source_root.clone()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir)?.flatten() {
                let source = entry.path();
                let Ok(relative) = source.strip_prefix(&source_root) else {
                    continue;
                };
                let target = target_root.join(relative);
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    std::fs::create_dir_all(&target)?;
                    stack.push(source);
                } else if !target.exists() {
                    if let Some(parent) = target.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    std::fs::copy(&source, &target)
                        .with_context(|| format!("install {}", target.display()))?;
                } else if std::fs::read(&target).ok() != std::fs::read(&source).ok() {
                    let mut default = target.clone().into_os_string();
                    default.push(".default");
                    std::fs::copy(&source, PathBuf::from(default))?;
                }
            }
        }
    }
    Ok(())
}

/// Print the caveats section at the end, like brew.
pub fn print_caveats(outcome: &Outcome) {
    if outcome.caveats.is_empty() {
        return;
    }
    ui::ohai("Caveats");
    for (name, text) in &outcome.caveats {
        ui::ohai(name);
        crate::ui::put(format_args!("{text}"));
        if !text.ends_with('\n') {
            crate::ui::say(format_args!(""));
        }
    }
}

/// Formulae installed but not required by any other installed formula's
/// runtime dependencies, and not installed on request (`autoremove`).
pub fn unneeded_dependencies(config: &Config, index: &Index) -> Vec<String> {
    let installed = cellar::installed_formulae(&config.paths);
    let mut required: HashSet<String> = HashSet::new();
    let mut on_request: HashSet<String> = HashSet::new();
    let mut receipts: HashMap<String, Option<cellar::Receipt>> = HashMap::new();
    let read = cellar::scan(&installed, |name| {
        cellar::current_keg(&config.paths, name).and_then(|keg| keg.receipt())
    });
    for (name, receipt) in installed.iter().zip(read) {
        if receipt
            .as_ref()
            .is_none_or(|receipt| receipt.installed_on_request != Some(false))
        {
            on_request.insert(name.clone());
        }
        receipts.insert(name.clone(), receipt);
    }
    for (name, receipt) in &receipts {
        let recorded = receipt
            .as_ref()
            .and_then(cellar::Receipt::runtime_dependency_racks);
        match recorded {
            Some(deps) => required.extend(deps),
            None => {
                if let Some(id) = index.resolve_formula(name)
                    && let Ok(closure) = runtime_closure(index, id)
                {
                    required.extend(
                        closure
                            .into_iter()
                            .map(|(id, _)| index.formula_name(id).to_owned()),
                    );
                }
            }
        }
    }
    installed
        .into_iter()
        .filter(|name| !on_request.contains(name) && !required.contains(name))
        .collect()
}

/// The kegs of an unneeded formula that `autoremove` removes, oldest first:
/// the versions of the current keg's tap whose receipts say they were not
/// installed on request.
pub fn unneeded_kegs(config: &Config, name: &str) -> Vec<Keg> {
    let tap = |keg: &Keg| {
        keg.receipt()
            .and_then(|receipt| receipt.tap().map(str::to_owned))
    };
    let Some(current) = cellar::current_keg(&config.paths, name) else {
        return Vec::new();
    };
    let current_tap = tap(&current);
    cellar::kegs(&config.paths, name)
        .into_iter()
        .filter(|keg| {
            keg.receipt()
                .is_some_and(|receipt| receipt.installed_on_request == Some(false))
                && tap(keg) == current_tap
        })
        .collect()
}

/// Installed core formulae that `fm outdated` reports (pinned ones included).
pub fn outdated_names(racks: &[Rack], index: &Index) -> Vec<String> {
    racks
        .iter()
        .filter(|rack| rack.tap().is_none())
        .filter_map(|rack| {
            let id = index.formula_id(&rack.name)?;
            crate::outdated::formula(index, rack, id).map(|outdated| outdated.name)
        })
        .collect()
}

/// Linux only: brew's `symlink_ld_so` and `setup_preferred_gcc_libs`.
/// Linux bottles use `<prefix>/lib/ld.so` as their ELF interpreter, so it
/// must point at the brewed glibc loader or the system one, and the
/// preferred GCC runtime libraries are linked into `<prefix>/lib`.
pub fn linux_global_setup(config: &Config) -> Result<()> {
    if config.platform.is_macos() {
        return Ok(());
    }
    let prefix = &config.paths.prefix;
    let lib = prefix.join("lib");
    let brewed_loader = prefix.join("opt/glibc/bin/ld.so");
    let glibc_installed = brewed_loader.exists();
    let candidates: &[&str] = match config.platform.arch {
        crate::config::Arch::Arm64 => &["/lib/ld-linux-aarch64.so.1", "/system/bin/linker64"],
        crate::config::Arch::X86_64 => {
            &["/lib64/ld-linux-x86-64.so.2", "/lib/ld-linux-x86-64.so.2"]
        }
    };
    let loader = if glibc_installed {
        Some(brewed_loader)
    } else {
        candidates
            .iter()
            .map(PathBuf::from)
            .find(|path| path.exists())
    };
    let link = lib.join("ld.so");
    match loader {
        Some(loader) if std::fs::read_link(&link).ok().as_deref() != Some(loader.as_path()) => {
            std::fs::create_dir_all(&lib).with_context(|| format!("create {}", lib.display()))?;
            let _ = std::fs::remove_file(&link);
            std::os::unix::fs::symlink(&loader, &link)
                .with_context(|| format!("create {}", link.display()))?;
        }
        Some(_) => {}
        None if !link.exists() => bail!(
            "Unable to locate the system's dynamic linker (looked for {}). Install glibc with your system package manager",
            candidates.join(", ")
        ),
        None => {}
    }
    let gcc = prefix.join("opt/gcc/lib/gcc/current");
    if gcc.is_dir() && !glibc_installed {
        for library in [
            "libatomic.so.1",
            "libgcc_s.so.1",
            "libgomp.so.1",
            "libstdc++.so.6",
        ] {
            let target = gcc.join(library);
            let link = lib.join(library);
            if target.exists()
                && std::fs::read_link(&link).ok().as_deref() != Some(target.as_path())
            {
                let _ = std::fs::remove_file(&link);
                let _ = std::os::unix::fs::symlink(&target, &link);
            }
        }
    } else if gcc.is_dir() {
        let conf_dir = prefix.join("etc/ld.so.conf.d");
        let conf = conf_dir.join("50-homebrew-preferred-gcc.conf");
        let content = format!(
            "# This file is generated by Homebrew. Do not modify.\n{}/opt/gcc/lib/gcc/current\n",
            prefix.display()
        );
        if std::fs::read_to_string(&conf).ok().as_deref() != Some(content.as_str()) {
            std::fs::create_dir_all(&conf_dir)?;
            crate::store::write_atomic(&conf, content.as_bytes())?;
            let _ = std::fs::remove_file(prefix.join("etc/ld.so.cache"));
            let _ = std::process::Command::new(prefix.join("opt/glibc/sbin/ldconfig")).status();
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn stale_staging_keeps_entries_of_running_processes() {
        let dir = tempfile::tempdir().unwrap();
        let platform = crate::config::Platform::detect();
        let paths = crate::config::Paths::resolve(&platform, |name| {
            (name == "FERMENT_PREFIX").then(|| dir.path().to_path_buf())
        });
        let root = super::staging_root(&paths);
        let me = std::process::id();
        for name in [
            format!("ferment-{me}"),
            format!("ferment-old-{me}-jq-1.7"),
            format!("ferment-fetch-{me}"),
            format!("ferment-{me}-vault-AbC123"),
            "ferment-2147483646".to_owned(),
            "ferment-vault-AbC123".to_owned(),
            "other".to_owned(),
        ] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        let mut stale: Vec<String> = super::stale_staging(&paths)
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        stale.sort();
        assert_eq!(stale, ["ferment-2147483646", "ferment-vault-AbC123"]);
    }
}
