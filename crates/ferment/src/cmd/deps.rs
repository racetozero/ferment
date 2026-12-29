//! `deps`, `uses`, `leaves` and `missing`: dependency questions answered
//! from the index's edge table and the receipts of installed kegs.

use super::Ctx;
use crate::args::Args;
use anyhow::{Result, bail};
use ferment_core::api::DepTags;
use ferment_core::config::Paths;
use ferment_core::index::{CaskId, FormulaId, Index};
use ferment_core::query::deps::{self, Dep, Includes, Recursive};
use ferment_core::query::installed::{self, Rack};
use ferment_core::query::names::{self, Only, Package};
use ferment_core::query::term;
use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Write as _;

/// A package whose dependencies a command asks about.
enum Dependent {
    Formula(FormulaId),
    Cask(CaskId),
    /// An installed formula outside the index; only its receipt is known.
    Installed(String, String),
}

struct World<'a> {
    index: &'a Index,
    paths: &'a Paths,
    /// Every installed formula by name, for the commands that visit all.
    racks: OnceCell<BTreeMap<String, Rack>>,
}

impl<'a> World<'a> {
    fn new(index: &'a Index, paths: &'a Paths) -> World<'a> {
        World {
            index,
            paths,
            racks: OnceCell::new(),
        }
    }

    /// Every installed formula, which later lookups then use.
    fn all_racks(&self) -> &BTreeMap<String, Rack> {
        self.racks.get_or_init(|| {
            installed::racks(self.paths)
                .into_iter()
                .map(|rack| (rack.name.clone(), rack))
                .collect()
        })
    }

    fn loaded(&self, name: &str) -> Option<&Rack> {
        self.racks.get()?.get(name)
    }

    /// What `f` finds in the rack `name`, or `None` when it is not installed.
    fn rack<R>(&self, name: &str, f: impl FnOnce(&Rack) -> Option<R>) -> Option<R> {
        match self.loaded(name) {
            Some(rack) => f(rack),
            None => f(&Rack::read(self.paths, name)?),
        }
    }

    fn rack_installed(&self, name: &str) -> bool {
        self.loaded(installed::short_name(name)).is_some()
            || installed::rack_installed(self.paths, name)
    }

    fn name(&self, dependent: &Dependent) -> String {
        match dependent {
            Dependent::Formula(id) => self.index.formula_name(*id).to_owned(),
            Dependent::Cask(id) => self.index.cask_token(*id).to_owned(),
            Dependent::Installed(name, _) => name.clone(),
        }
    }

    fn full_name(&self, dependent: &Dependent) -> String {
        match dependent {
            Dependent::Installed(_, full) => full.clone(),
            other => self.name(other),
        }
    }

    fn installed(&self, dependent: &Dependent) -> bool {
        match dependent {
            Dependent::Formula(id) => self
                .rack(self.index.formula_name(*id), |rack| {
                    rack.tap().is_none().then_some(())
                })
                .is_some(),
            Dependent::Cask(id) => {
                installed::InstalledCask::read(self.paths, self.index.cask_token(*id)).is_some()
            }
            Dependent::Installed(..) => true,
        }
    }

    /// Direct dependencies (brew's `select_includes(dependent.deps, ...)`).
    fn direct(&self, dependent: &Dependent, includes: Includes) -> Vec<Dep> {
        match dependent {
            Dependent::Formula(id) => deps::direct(self.index, *id, includes),
            Dependent::Cask(id) => {
                let (formulae, casks) = deps::cask_depends_on(self.index, *id);
                formulae
                    .into_iter()
                    .chain(casks)
                    .map(|name| Dep {
                        id: self.index.resolve_formula(&name),
                        name,
                        tags: DepTags::default(),
                    })
                    .collect()
            }
            Dependent::Installed(name, _) => self
                .rack(name, |rack| {
                    let deps = rack.receipt()?.runtime_dependencies.clone()?;
                    Some(
                        deps.into_iter()
                            .filter(|dep| dep.declared_directly == Some(true))
                            .map(|dep| Dep {
                                id: self.index.formula_id(&dep.full_name),
                                name: dep.full_name,
                                tags: DepTags::default(),
                            })
                            .collect(),
                    )
                })
                .unwrap_or_default(),
        }
    }

    /// Recursive dependencies (brew's `recursive_dep_includes`).
    fn recursive(
        &self,
        dependent: &Dependent,
        includes: Includes,
        memo: &mut Recursive<'_>,
    ) -> Vec<Dep> {
        match dependent {
            Dependent::Formula(id) => {
                let mut fresh = Recursive::new(self.index, includes);
                if includes.test {
                    fresh.of(*id)
                } else {
                    memo.of(*id)
                }
            }
            _ => {
                let mut all = Vec::new();
                for dep in self.direct(dependent, includes) {
                    if let Some(id) = dep.id {
                        all.extend(memo.of(id));
                    }
                    all.push(dep);
                }
                let mut seen = HashSet::new();
                all.retain(|dep| seen.insert(dep.name.clone()));
                all
            }
        }
    }

    /// The receipt's runtime dependencies of an installed formula, else the
    /// recursive runtime dependencies from the index (brew's
    /// `runtime_dependencies`).
    fn runtime(&self, dependent: &Dependent, memo: &mut Recursive<'_>) -> Vec<Dep> {
        let recorded = |rack: &Rack| {
            let names = rack.runtime_dependency_names()?;
            Some(
                names
                    .into_iter()
                    .map(|name| Dep {
                        id: self.index.formula_id(name),
                        name: name.to_owned(),
                        tags: DepTags::default(),
                    })
                    .collect(),
            )
        };
        let found = match dependent {
            Dependent::Formula(id) => self.rack(self.index.formula_name(*id), |rack| {
                rack.tap().is_none().then(|| recorded(rack)).flatten()
            }),
            Dependent::Installed(name, _) => self.rack(name, recorded),
            Dependent::Cask(_) => None,
        };
        if let Some(found) = found {
            return found;
        }
        self.recursive(dependent, Includes::default(), memo)
    }
}

fn resolve_dependents(ctx: &mut Ctx, named: &[String], only: Only) -> Result<Vec<Dependent>> {
    let paths = ctx.config.paths.clone();
    let index = ctx.index()?;
    named
        .iter()
        .map(|name| {
            match names::resolve(index, &paths, name, only).map_err(anyhow::Error::msg)? {
                Package::Formula(id) => Ok(Dependent::Formula(id)),
                Package::Cask(id) => Ok(Dependent::Cask(id)),
                Package::Installed { name, full_name } => Ok(Dependent::Installed(name, full_name)),
            }
        })
        .collect()
}

/// Every installed package.
fn installed_dependents(world: &World<'_>, only: Only) -> Vec<Dependent> {
    let (index, paths) = (world.index, world.paths);
    let mut all = Vec::new();
    if only.formulae() {
        for rack in world.all_racks().values() {
            all.push(match (rack.tap(), index.formula_id(&rack.name)) {
                (None, Some(id)) => Dependent::Formula(id),
                _ => Dependent::Installed(rack.name.clone(), rack.full_name()),
            });
        }
    }
    if only.casks() {
        for cask in installed::casks(paths) {
            if let Some(id) = index.cask_id(&cask.token) {
                all.push(Dependent::Cask(id));
            } else {
                let tap = cask.receipt(paths).and_then(|receipt| {
                    receipt
                        .pointer("/source/tap")
                        .and_then(|tap| tap.as_str())
                        .map(str::to_owned)
                });
                let full_name =
                    tap.map_or_else(|| cask.token.clone(), |tap| format!("{tap}/{}", cask.token));
                all.push(Dependent::Installed(cask.token.clone(), full_name));
            }
        }
    }
    all
}

fn display_name(dep: &Dep, full_name: bool, annotate: bool, tree: bool, index: &Index) -> String {
    let mut text = if full_name {
        dep.id
            .map_or_else(|| dep.name.clone(), |id| index.formula_name(id).to_owned())
    } else {
        dep.name.clone()
    };
    if annotate {
        if tree {
            text.push(' ');
        }
        for (bit, label) in [
            (DepTags::BUILD, " [build]"),
            (DepTags::TEST, " [test]"),
            (DepTags::OPTIONAL, " [optional]"),
            (DepTags::RECOMMENDED, " [recommended]"),
            (DepTags::IMPLICIT, " [implicit]"),
        ] {
            if dep.tags.has(bit) {
                text.push_str(label);
            }
        }
    }
    text
}

pub fn deps(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let tree = args.flag(&["--tree"]);
    let installed_flag = args.flag(&["--installed"]);
    let includes = Includes {
        build: args.flag(&["--include-build"]),
        test: args.flag(&["--include-test"]),
        optional: args.flag(&["--include-optional"]),
        skip_recommended: args.flag(&["--skip-recommended"]),
    };
    let include_implicit = args.flag(&["--include-implicit"]);
    let include_requirements = args.flag(&["--include-requirements"]);
    let direct = args.flag(&["--direct", "-1"]);
    let topological = args.flag(&["--topological", "-n"]);
    let union = args.flag(&["--union"]);
    let full_name = args.flag(&["--full-name"]);
    let annotate = args.flag(&["--annotate"]);
    let missing = args.flag(&["--missing"]);
    let for_each = args.flag(&["--for-each"]);
    let prune = args.flag(&["--prune"]);
    let only = Only::from_flags(
        args.flag(&["--formula", "--formulae"]),
        args.flag(&["--cask", "--casks"]),
    )
    .map_err(anyhow::Error::msg)?;
    for unsupported in ["--graph", "--dot", "--HEAD"] {
        if args.flag(&[unsupported]) {
            bail!(
                "`fm deps {unsupported}` is not implemented in this version of ferment yet. Update with `fm self-update`"
            );
        }
    }
    if args.value("--os").is_some() || args.value("--arch").is_some() {
        bail!(
            "`fm deps --os/--arch` is not supported yet; ferment answers for this platform only. Remove the flag"
        );
    }
    let named = args.named()?;
    let paths = ctx.config.paths.clone();
    let inputs = resolve_dependents(ctx, &named, only)?;
    let index = ctx.index()?;
    let world = World::new(index, &paths);
    let mut memo = Recursive::new(index, includes);

    let all_installed = installed_flag || inputs.iter().all(|input| world.installed(input));
    let mut reason = None;
    if !all_installed {
        reason = Some(if installed_flag {
            "not all the named formulae were installed".to_owned()
        } else {
            "`--installed` was not passed".to_owned()
        });
    }
    for (on, flag) in [
        (direct, "--direct"),
        (tree, "--tree"),
        (includes.skip_recommended, "--skip-recommended"),
        (missing, "--missing"),
        (include_implicit, "--include-implicit"),
        (includes.build, "--include-build"),
        (includes.test, "--include-test"),
        (includes.optional, "--include-optional"),
    ] {
        if on {
            reason = Some(format!("{flag} was passed"));
        }
    }
    let use_runtime = reason.is_none();
    if let Some(reason) = &reason
        && std::env::var_os("HOMEBREW_NO_ENV_HINTS").is_none()
    {
        ferment_core::ui::warn(&format!(
            "`fm deps` is not the actual runtime dependencies because {reason}.\nThis means dependencies may differ from a formula's declared dependencies.\nHide these hints with `HOMEBREW_NO_ENV_HINTS=1` (see `man brew`)."
        ));
    }
    let recursive = !direct;
    let deps_of = |dependent: &Dependent, memo: &mut Recursive<'_>| -> Vec<Dep> {
        let mut found = if use_runtime {
            world.runtime(dependent, memo)
        } else if recursive {
            world.recursive(dependent, includes, memo)
        } else {
            world.direct(dependent, includes)
        };
        if installed_flag {
            found.retain(|dep| world.rack_installed(&dep.name));
        }
        if missing {
            found.retain(|dep| !world.rack_installed(&dep.name));
        }
        found
    };
    let _ = include_requirements;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let sort_by_name = |list: &mut Vec<Dependent>| {
        list.sort_by_key(|dependent| world.name(dependent));
    };

    if tree {
        let mut dependents = if !inputs.is_empty() {
            inputs
        } else if installed_flag {
            installed_dependents(&world, only)
        } else {
            bail!(
                "This command requires a formula argument. Run `fm deps --tree FORMULA` or `fm deps --tree --installed`"
            );
        };
        sort_by_name(&mut dependents);
        let mut failed = false;
        for dependent in &dependents {
            writeln!(out, "{}", world.full_name(dependent))?;
            let mut seen: Vec<String> = Vec::new();
            let mut pruned: HashSet<String> = HashSet::new();
            print_tree(
                &world,
                dependent,
                &mut TreeState {
                    seen: &mut seen,
                    pruned: &mut pruned,
                    failed: &mut failed,
                },
                "",
                recursive,
                &TreeOptions {
                    includes,
                    full_name,
                    annotate,
                    prune,
                    missing,
                },
                &mut out,
            )?;
            writeln!(out)?;
        }
        out.flush()?;
        return Ok(u8::from(failed));
    }

    let puts_deps = |dependents: Vec<Dependent>,
                     memo: &mut Recursive<'_>,
                     out: &mut dyn std::io::Write|
     -> Result<()> {
        for dependent in &dependents {
            let mut found = deps_of(dependent, memo);
            found.sort_by(|a, b| a.name.cmp(&b.name));
            let shown: Vec<String> = found
                .iter()
                .map(|dep| display_name(dep, full_name, annotate, false, index))
                .collect();
            writeln!(out, "{}: {}", world.full_name(dependent), shown.join(" "))?;
        }
        Ok(())
    };

    if inputs.is_empty() {
        let mut dependents = if installed_flag {
            installed_dependents(&world, only)
        } else {
            let mut all: Vec<Dependent> = Vec::new();
            if only.formulae() {
                all.extend((0..index.formula_count()).map(Dependent::Formula));
            }
            if only.casks() {
                all.extend((0..index.cask_count()).map(Dependent::Cask));
            }
            all
        };
        sort_by_name(&mut dependents);
        puts_deps(dependents, &mut memo, &mut out)?;
        out.flush()?;
        return Ok(0);
    }
    if for_each {
        let mut dependents = inputs;
        sort_by_name(&mut dependents);
        puts_deps(dependents, &mut memo, &mut out)?;
        out.flush()?;
        return Ok(0);
    }

    let mut combined: Option<Vec<Dep>> = None;
    for input in &inputs {
        let found = deps_of(input, &mut memo);
        combined = Some(match combined {
            None => found,
            Some(previous) if union => {
                let mut merged = previous;
                for dep in found {
                    if !merged
                        .iter()
                        .any(|known| known.name == dep.name && known.tags == dep.tags)
                    {
                        merged.push(dep);
                    }
                }
                merged
            }
            Some(previous) => previous
                .into_iter()
                .filter(|dep| {
                    found
                        .iter()
                        .any(|other| other.name == dep.name && other.tags == dep.tags)
                })
                .collect(),
        });
    }
    let mut shown: Vec<String> = Vec::new();
    for dep in combined.unwrap_or_default() {
        let text = display_name(&dep, full_name, annotate, false, index);
        if !shown.contains(&text) {
            shown.push(text);
        }
    }
    if !topological {
        shown.sort();
    }
    for line in shown {
        writeln!(out, "{line}")?;
    }
    out.flush()?;
    Ok(0)
}

struct TreeOptions {
    includes: Includes,
    full_name: bool,
    annotate: bool,
    prune: bool,
    missing: bool,
}

struct TreeState<'s> {
    seen: &'s mut Vec<String>,
    pruned: &'s mut HashSet<String>,
    failed: &'s mut bool,
}

/// brew's `recursive_deps_tree`: `├──`/`└──` branches in declared order,
/// circular dependencies marked and counted as a failure.
fn print_tree(
    world: &World<'_>,
    dependent: &Dependent,
    state: &mut TreeState<'_>,
    prefix: &str,
    recursive: bool,
    options: &TreeOptions,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    let mut deps = world.direct(dependent, options.includes);
    if options.missing {
        deps.retain(|dep| !world.rack_installed(&dep.name));
    }
    let name = world.name(dependent);
    state.seen.push(name.clone());
    state.pruned.insert(name.clone());
    let last = deps.len().saturating_sub(1);
    for (position, dep) in deps.iter().enumerate() {
        let branch = if position == last {
            "└──"
        } else {
            "├──"
        };
        let mut line = format!(
            "{branch} {}",
            display_name(dep, options.full_name, options.annotate, true, world.index)
        );
        let circular = state.seen.contains(&dep.name);
        let pruned = options.prune && state.pruned.contains(&dep.name);
        if circular {
            line.push_str(" (CIRCULAR DEPENDENCY)");
            *state.failed = true;
        } else if pruned {
            line.push_str(" (PRUNED)");
        }
        writeln!(out, "{prefix}{line}")?;
        if !recursive || circular || pruned {
            continue;
        }
        let addition = if position == last { "    " } else { "│   " };
        if let Some(id) = dep.id {
            print_tree(
                world,
                &Dependent::Formula(id),
                state,
                &format!("{prefix}{addition}"),
                true,
                options,
                out,
            )?;
        }
    }
    state.seen.retain(|seen| *seen != name);
    Ok(())
}

pub fn uses(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let installed_flag = args.flag(&["--installed"]);
    let recursive = args.flag(&["--recursive"]);
    let missing = args.flag(&["--missing"]);
    let includes = Includes {
        build: args.flag(&["--include-build"]),
        test: args.flag(&["--include-test"]),
        optional: args.flag(&["--include-optional"]),
        skip_recommended: args.flag(&["--skip-recommended"]),
    };
    let include_implicit = args.flag(&["--include-implicit"]);
    args.flag(&["--eval-all"]);
    let only = Only::from_flags(
        args.flag(&["--formula", "--formulae"]),
        args.flag(&["--cask", "--casks"]),
    )
    .map_err(anyhow::Error::msg)?;
    let named = args.named()?;
    if named.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 formula argument. Run `fm uses FORMULA`"
        );
    }
    let paths = ctx.config.paths.clone();
    let index = ctx.index()?;
    let world = World::new(index, &paths);

    // The used formulae: (name, possible names). Unknown names warn, like brew.
    let mut used: Vec<(String, Vec<String>)> = Vec::new();
    let mut used_missing = false;
    for name in &named {
        match names::resolve(index, &paths, name, Only::Formula) {
            Ok(Package::Formula(id)) => used.push((
                index.formula_name(id).to_owned(),
                names::possible_names(index, id),
            )),
            Ok(Package::Installed { name, .. }) => used.push((name.clone(), vec![name])),
            Ok(Package::Cask(_)) => unreachable!("formula-only resolution returned a cask"),
            Err(message) => {
                ferment_core::ui::warn(&message);
                used_missing = true;
            }
        }
    }
    if used_missing {
        used = named
            .iter()
            .map(|name| (name.clone(), vec![name.clone()]))
            .collect();
    }
    let use_runtime = installed_flag
        && !used_missing
        && !include_implicit
        && !includes.build
        && !includes.test
        && !includes.optional
        && !includes.skip_recommended;

    let mut memo = Recursive::new(index, includes);
    let mut found: BTreeSet<String> = BTreeSet::new();
    let uses_all = |deps: &[Dep]| {
        used.iter().all(|(_, possible)| {
            deps.iter().any(|dep| {
                possible
                    .iter()
                    .any(|name| installed::short_name(&dep.name) == name)
            })
        })
    };

    if use_runtime {
        if only.formulae() {
            for rack in installed::racks(&paths) {
                let Some(dep_names) = rack.runtime_dependency_names() else {
                    continue;
                };
                let uses = used.iter().all(|(_, possible)| {
                    dep_names.iter().any(|dep| {
                        possible
                            .iter()
                            .any(|name| installed::short_name(dep) == name)
                    })
                });
                if uses {
                    found.insert(rack.full_name());
                }
            }
        }
        if only.casks() {
            for dependent in installed_dependents(&world, Only::Cask) {
                let deps = if recursive {
                    world.recursive(&dependent, includes, &mut memo)
                } else {
                    world.direct(&dependent, includes)
                };
                if uses_all(&deps) {
                    found.insert(world.full_name(&dependent));
                }
            }
        }
    } else {
        let mut candidates: Vec<Dependent> = if installed_flag {
            installed_dependents(&world, only)
        } else {
            let mut all = Vec::new();
            if only.formulae() {
                all.extend((0..index.formula_count()).map(Dependent::Formula));
            }
            if only.casks() {
                all.extend((0..index.cask_count()).map(Dependent::Cask));
            }
            all
        };
        if missing {
            candidates.retain(|candidate| !world.installed(candidate));
        }
        for candidate in &candidates {
            let mut deps = if recursive {
                world.recursive(candidate, includes, &mut memo)
            } else {
                world.direct(candidate, includes)
            };
            if missing {
                deps.retain(|dep| !world.rack_installed(&dep.name));
            }
            if uses_all(&deps) {
                found.insert(world.full_name(candidate));
            }
        }
    }
    if found.is_empty() {
        return Ok(0);
    }
    let items: Vec<String> = found.into_iter().collect();
    print!("{}", term::columns(&items));
    if used_missing {
        bail!("Missing formulae should not have dependents! Check the names passed to `fm uses`");
    }
    Ok(0)
}

pub fn leaves(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let on_request = args.flag(&["--installed-on-request", "-r"]);
    let as_dependency = args.flag(&["--installed-as-dependency", "-p"]);
    args.named()?;
    let paths = ctx.config.paths.clone();
    let index = ctx.index()?;
    let world = World::new(index, &paths);
    let racks = installed::racks(&paths);
    let mut memo = Recursive::new(index, Includes::default());
    let mut dep_names: HashSet<String> = HashSet::new();
    for rack in &racks {
        match rack.runtime_dependency_names() {
            Some(names) => dep_names.extend(
                names
                    .iter()
                    .map(|name| installed::short_name(name).to_owned()),
            ),
            None => {
                if let Some(id) = index.formula_id(&rack.name) {
                    dep_names.extend(memo.of(id).into_iter().map(|dep| dep.name));
                }
            }
        }
    }
    for cask in installed::casks(&paths) {
        if let Some(id) = index.cask_id(&cask.token) {
            let dependent = Dependent::Cask(id);
            dep_names.extend(
                world
                    .direct(&dependent, Includes::default())
                    .into_iter()
                    .map(|dep| installed::short_name(&dep.name).to_owned()),
            );
        }
    }
    let mut leaves: Vec<String> = racks
        .iter()
        .filter(|rack| {
            let possible = match (rack.tap(), index.formula_id(&rack.name)) {
                (None, Some(id)) => names::possible_names(index, id),
                _ => vec![rack.name.clone()],
            };
            !possible.iter().any(|name| dep_names.contains(name))
        })
        .filter(|rack| !on_request || rack.on_request())
        .filter(|rack| !as_dependency || !rack.on_request())
        .map(Rack::full_name)
        .collect();
    leaves.sort();
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for leaf in leaves {
        writeln!(out, "{leaf}")?;
    }
    out.flush()?;
    Ok(0)
}

pub fn missing(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let hide_value = args.value("--hide");
    let hiding = hide_value.is_some();
    let hide: Vec<String> = hide_value
        .map(|list| {
            list.split(',')
                .filter(|item| !item.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let named = args.named()?;
    let paths = ctx.config.paths.clone();
    if !paths.cellar.exists() && !paths.caskroom.exists() {
        return Ok(0);
    }
    let index = ctx.index()?;
    let world = World::new(index, &paths);
    let (formulae, casks): (Vec<Dependent>, Vec<String>) = if named.is_empty() {
        (
            installed_dependents(&world, Only::Formula),
            installed::casks(&paths)
                .into_iter()
                .map(|cask| cask.token)
                .collect(),
        )
    } else {
        let mut formulae = Vec::new();
        let mut casks = Vec::new();
        for name in &named {
            match names::resolve(index, &paths, name, Only::Any).map_err(anyhow::Error::msg)? {
                Package::Formula(id) => formulae.push(Dependent::Formula(id)),
                Package::Installed { name, full_name } => {
                    formulae.push(Dependent::Installed(name, full_name))
                }
                Package::Cask(id) => casks.push(index.cask_token(id).to_owned()),
            }
        }
        (formulae, casks)
    };
    let mut memo = Recursive::new(index, Includes::default());
    let show_name = formulae.len() + casks.len() > 1;
    let mut all_missing: Vec<String> = Vec::new();
    let mut lines = Vec::new();
    for formula in &formulae {
        if !world.installed(formula) {
            continue;
        }
        let missing: Vec<String> = world
            .runtime(formula, &mut memo)
            .into_iter()
            .map(|dep| dep.name)
            .filter(|full| {
                let short = installed::short_name(full);
                let installed = world.loaded(short).is_some()
                    || paths.cellar.join(short).is_dir()
                    || paths.opt().join(short).is_dir();
                hide.iter().any(|hidden| hidden == short) || !installed
            })
            .collect();
        if !missing.is_empty() {
            lines.push((world.full_name(formula), missing));
        }
    }
    for token in &casks {
        let Some(cask) = installed::InstalledCask::read(&paths, token) else {
            continue;
        };
        let Some(receipt) = cask.receipt(&paths) else {
            continue;
        };
        let Some(types) = receipt
            .get("runtime_dependencies")
            .and_then(|deps| deps.as_object())
        else {
            continue;
        };
        let mut missing = Vec::new();
        for (kind, deps) in types {
            for dep in deps.as_array().into_iter().flatten() {
                let Some(full) = dep
                    .get("full_name")
                    .and_then(|name| name.as_str())
                    .filter(|name| !name.is_empty())
                else {
                    continue;
                };
                let short = installed::short_name(full);
                let installed = match kind.as_str() {
                    "cask" => paths.caskroom.join(short).is_dir(),
                    "formula" => paths.cellar.join(short).is_dir(),
                    _ => true,
                };
                if hide.iter().any(|hidden| hidden == short) || !installed {
                    missing.push(full.to_owned());
                }
            }
        }
        missing.sort();
        if !missing.is_empty() {
            lines.push((token.clone(), missing));
        }
    }
    let mut out = std::io::stdout().lock();
    for (name, missing) in &lines {
        all_missing.extend(missing.iter().cloned());
        if show_name {
            writeln!(out, "{name}: {}", missing.join(" "))?;
        } else {
            writeln!(out, "{}", missing.join(" "))?;
        }
    }
    if lines.is_empty() {
        return Ok(0);
    }
    if !hiding {
        all_missing.sort();
        all_missing.dedup();
        ferment_core::ui::warn(&format!(
            "You should `fm install` the missing dependencies:\n  fm install --as-dependency {}\n",
            all_missing.join(" ")
        ));
    }
    Ok(1)
}
