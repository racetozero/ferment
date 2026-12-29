//! Name resolution for named arguments, with brew's error texts, and the
//! formula and cask names of third-party taps on disk.

use super::installed::Rack;
use super::spell;
use crate::config::Paths;
use crate::index::{CaskId, FormulaId, Index, formula_flags};
use std::path::{Path, PathBuf};

/// Which kinds a named argument may resolve to (`--formula` / `--cask`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Only {
    Any,
    Formula,
    Cask,
}

impl Only {
    /// Read `--formula`/`--formulae` and `--cask`/`--casks` from two flags.
    pub fn from_flags(formula: bool, cask: bool) -> Result<Only, String> {
        match (formula, cask) {
            (true, true) => Err(
                "Options --formula and --cask are mutually exclusive. Pass only one of them"
                    .to_owned(),
            ),
            (true, false) => Ok(Only::Formula),
            (false, true) => Ok(Only::Cask),
            (false, false) => Ok(Only::Any),
        }
    }

    pub fn formulae(self) -> bool {
        self != Only::Cask
    }

    pub fn casks(self) -> bool {
        self != Only::Formula
    }
}

/// A resolved named argument.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Package {
    /// A homebrew/core formula from the index.
    Formula(FormulaId),
    /// A homebrew/cask cask from the index.
    Cask(CaskId),
    /// An installed formula that is not in the index (a tap formula);
    /// only its rack and receipt are known.
    Installed { name: String, full_name: String },
}

/// One `.rb` file of a third-party tap.
#[derive(Debug, Clone)]
pub struct TapItem {
    /// `user/repo` as brew names the tap.
    pub tap: String,
    pub name: String,
    pub path: PathBuf,
}

impl TapItem {
    pub fn full_name(&self) -> String {
        format!("{}/{}", self.tap, self.name)
    }
}

fn collect_rb(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            collect_rb(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rb") {
            out.push(path);
        }
    }
}

/// Every tap directory: `(user/repo, path)`, sorted.
pub fn taps(paths: &Paths) -> Vec<(String, PathBuf)> {
    let mut taps = Vec::new();
    let Ok(users) = std::fs::read_dir(paths.taps()) else {
        return taps;
    };
    for user in users.flatten() {
        let Ok(repos) = std::fs::read_dir(user.path()) else {
            continue;
        };
        for repo in repos.flatten() {
            let repo_name = repo.file_name().to_string_lossy().into_owned();
            let short = repo_name
                .strip_prefix("homebrew-")
                .or_else(|| repo_name.strip_prefix("linuxbrew-"))
                .unwrap_or(&repo_name);
            taps.push((
                format!("{}/{short}", user.file_name().to_string_lossy()),
                repo.path(),
            ));
        }
    }
    taps.sort();
    taps
}

/// Formulae (`Formula/`, `HomebrewFormula/`, or top-level `.rb` files) or
/// casks (`Casks/`) of every tapped third-party tap, sorted by full name.
pub fn tap_items(paths: &Paths, casks: bool) -> Vec<TapItem> {
    let mut items = Vec::new();
    for (tap, dir) in taps(paths) {
        if tap == "homebrew/core" || tap == "homebrew/cask" {
            continue;
        }
        let mut files = Vec::new();
        if casks {
            collect_rb(&dir.join("Casks"), &mut files);
        } else if dir.join("Formula").is_dir() {
            collect_rb(&dir.join("Formula"), &mut files);
        } else if dir.join("HomebrewFormula").is_dir() {
            collect_rb(&dir.join("HomebrewFormula"), &mut files);
        } else if let Ok(entries) = std::fs::read_dir(&dir) {
            files.extend(
                entries.flatten().map(|entry| entry.path()).filter(|path| {
                    path.extension().is_some_and(|ext| ext == "rb") && path.is_file()
                }),
            );
        }
        for path in files {
            let Some(name) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            items.push(TapItem {
                tap: tap.clone(),
                name: name.to_owned(),
                path: path.clone(),
            });
        }
    }
    items.sort_by_key(TapItem::full_name);
    items
}

/// Trusted taps and the trusted items under `key` (`trustedformulae`,
/// `trustedcasks`) from brew's trust store, `trust.json`.
pub fn trust_store(key: &str) -> (Vec<String>, Vec<String>) {
    use crate::trust::{Kind, entries};
    let kind = match key {
        "trustedcasks" => Kind::Cask,
        "trustedcommands" => Kind::Command,
        "trustedtaps" => Kind::Tap,
        _ => Kind::Formula,
    };
    (entries(Kind::Tap), entries(kind))
}

/// brew's `FormulaUnavailableError` text with the spell-checker suffix.
pub fn no_formula_error(index: &Index, paths: &Paths, name: &str) -> String {
    let tap_items = tap_items(paths, false);
    let mut names: Vec<&str> = (0..index.formula_count())
        .map(|id| index.formula_name(id))
        .collect();
    names.extend(tap_items.iter().map(|item| item.name.as_str()));
    names.sort_unstable();
    names.dedup();
    let full_names: Vec<String> = tap_items.iter().map(TapItem::full_name).collect();
    let dictionary = names
        .iter()
        .copied()
        .chain(full_names.iter().map(String::as_str));
    let suggestions = spell::correct(dictionary, name);
    if suggestions.is_empty() {
        format!("No available formula with the name \"{name}\".")
    } else {
        format!(
            "No available formula with the name \"{name}\". Did you mean {}?",
            spell::to_sentence(&suggestions)
        )
    }
}

pub fn no_cask_error(name: &str) -> String {
    format!("Cask '{name}' is unavailable: No Cask with this name exists.")
}

/// The error for a `user/repo/name` argument that resolves to nothing.
pub fn no_tap_item_error(paths: &Paths, name: &str) -> String {
    let mut parts = name.splitn(3, '/');
    let (user, repo) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let tap = format!("{user}/{repo}");
    if !taps(paths)
        .iter()
        .any(|(known, _)| *known == tap.to_lowercase())
    {
        return format!(
            "No available formula or cask with the name \"{name}\".\nThis command requires the tap {tap}.\nIf you trust this tap, tap it explicitly and then try again:\n  fm tap {tap}"
        );
    }
    format!("No available formula or cask with the name \"{name}\".")
}

/// An installed rack whose receipt names `tap` (or any tap when `tap` is
/// `None`) and that is not a core formula.
fn installed_tap_formula(
    paths: &Paths,
    index: &Index,
    name: &str,
    tap: Option<&str>,
) -> Option<Package> {
    let rack = Rack::read(paths, name)?;
    let full_name = rack.full_name();
    match tap {
        Some(tap) if rack.tap() != Some(tap) => None,
        None if index.formula_id(name).is_some() => None,
        _ => Some(Package::Installed {
            name: rack.name.clone(),
            full_name,
        }),
    }
}

/// Resolve one named argument the way brew's `to_formulae_and_casks` does:
/// a formula first (name, alias, rename), then a cask (token, rename),
/// then an installed tap formula. The error text names the right kind.
pub fn resolve(index: &Index, paths: &Paths, name: &str, only: Only) -> Result<Package, String> {
    let slashes = name.matches('/').count();
    if slashes >= 2 && !name.starts_with("homebrew/core/") && !name.starts_with("homebrew/cask/") {
        let (tap, short) = name.rsplit_once('/').unwrap_or(("", name));
        if only.formulae()
            && let Some(found) =
                installed_tap_formula(paths, index, short, Some(&tap.to_lowercase()))
        {
            return Ok(found);
        }
        return Err(no_tap_item_error(paths, name));
    }
    // brew: an installed formula from a third-party tap wins over the core
    // formula of the same name, with a warning.
    if only.formulae()
        && !name.contains('/')
        && let Some(rack) = Rack::read(paths, &name.to_lowercase())
        && rack
            .tap()
            .is_some_and(|tap| !tap.is_empty() && tap != "homebrew/core")
    {
        if index.formula_id(&rack.name).is_some() {
            crate::ui::warn(&format!(
                "`{}` shadows `homebrew/core/{}`.",
                rack.name, rack.name
            ));
        }
        return Ok(Package::Installed {
            name: rack.name.clone(),
            full_name: rack.full_name(),
        });
    }
    if only.formulae()
        && !name.starts_with("homebrew/cask/")
        && let Some(id) = index.resolve_formula(name)
    {
        return Ok(Package::Formula(id));
    }
    if only.casks()
        && !name.starts_with("homebrew/core/")
        && let Some(id) = index.resolve_cask(name)
    {
        return Ok(Package::Cask(id));
    }
    if only.formulae()
        && let Some(found) = installed_tap_formula(paths, index, &name.to_lowercase(), None)
    {
        return Ok(found);
    }
    match only {
        Only::Cask => Err(no_cask_error(name)),
        _ => Err(no_formula_error(index, paths, name)),
    }
}

/// The rack name of a package, for Cellar lookups.
pub fn rack_name<'a>(index: &'a Index, package: &'a Package) -> &'a str {
    match package {
        Package::Formula(id) => index.formula_name(*id),
        Package::Cask(id) => index.cask_token(*id),
        Package::Installed { name, .. } => name,
    }
}

/// Names a formula may appear under in receipts: its name, its old names
/// and its aliases (brew's `possible_names`).
pub fn possible_names(index: &Index, id: FormulaId) -> Vec<String> {
    let name = index.formula_name(id);
    let mut names = vec![name.to_owned()];
    names.extend(index.aliases_of(name).into_iter().map(str::to_owned));
    if index.formula_flags(id) & formula_flags::HAS_OLD_NAMES != 0
        && let Ok(bytes) = index.formula_json(id)
        && let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes)
        && let Some(oldnames) = value.get("oldnames").and_then(|v| v.as_array())
    {
        names.extend(
            oldnames
                .iter()
                .filter_map(|v| v.as_str())
                .map(str::to_owned),
        );
    }
    names
}
