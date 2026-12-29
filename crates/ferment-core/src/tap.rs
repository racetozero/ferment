//! Third-party taps: git repositories of Ruby formulae and casks under
//! `<repository>/Library/Taps/<user>/homebrew-<repo>`, evaluated with the
//! `ferment-rb` Ruby subset instead of a Ruby interpreter.

use crate::cellar::{self, Keg};
use crate::config::{Arch, Config, Os, Paths};
use crate::link::{self, LinkOptions};
use crate::query::installed::Rack;
use crate::ui;
use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Command;

/// `user/repo` as typed; the directory is `user/homebrew-repo`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TapName {
    pub user: String,
    pub repo: String,
}

impl TapName {
    /// Parse `user/repo` or `user/homebrew-repo` (case-insensitive, like brew).
    pub fn parse(text: &str) -> Option<TapName> {
        let (user, repo) = text.split_once('/')?;
        // brew's `[\w-]+`: a part like `..` would leave the Taps folder.
        let word = |part: &str| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        };
        if !word(user) || !word(repo) {
            return None;
        }
        let repo = repo.to_ascii_lowercase();
        let repo = repo.strip_prefix("homebrew-").unwrap_or(&repo).to_owned();
        Some(TapName {
            user: user.to_ascii_lowercase(),
            repo,
        })
    }

    pub fn full(&self) -> String {
        format!("{}/{}", self.user, self.repo)
    }

    pub fn path(&self, paths: &Paths) -> PathBuf {
        paths
            .taps()
            .join(&self.user)
            .join(format!("homebrew-{}", self.repo))
    }

    pub fn remote(&self) -> String {
        format!("https://github.com/{}/homebrew-{}", self.user, self.repo)
    }

    pub fn is_official(&self) -> bool {
        self.user == "homebrew"
    }
}

/// Split `user/repo/name` into its tap and item name.
pub fn split_full_name(full: &str) -> Option<(TapName, String)> {
    let mut parts = full.splitn(3, '/');
    let (user, repo, name) = (parts.next()?, parts.next()?, parts.next()?);
    if name.is_empty() || name.contains('/') {
        return None;
    }
    Some((
        TapName::parse(&format!("{user}/{repo}"))?,
        name.to_ascii_lowercase(),
    ))
}

/// Taps present on disk, sorted.
pub fn installed_taps(paths: &Paths) -> Vec<TapName> {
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
            if repo.path().is_dir()
                && let Some(tap) = TapName::parse(&format!(
                    "{}/{repo_name}",
                    user.file_name().to_string_lossy()
                ))
            {
                taps.push(tap);
            }
        }
    }
    taps.sort_by_key(TapName::full);
    taps
}

/// Clone a tap. Returns false when it was already tapped.
pub fn tap(paths: &Paths, tap: &TapName, url: Option<&str>, quiet: bool) -> Result<bool> {
    tap_with(paths, tap, url, quiet, false)
}

/// [`tap`] with `force`, which brew requires for homebrew/core and
/// homebrew/cask (packages normally come from the API).
pub fn tap_with(
    paths: &Paths,
    tap: &TapName,
    url: Option<&str>,
    quiet: bool,
    force: bool,
) -> Result<bool> {
    let dir = tap.path(paths);
    if dir.join(".git").exists() || dir.is_dir() {
        return Ok(false);
    }
    if tap.is_official()
        && matches!(tap.repo.as_str(), "core" | "cask")
        && !force
        && std::env::var_os("HOMEBREW_NO_INSTALL_FROM_API").is_none()
    {
        bail!(
            "Tapping {} is no longer typically necessary.\nAdd --force if you are sure you need it for contributing to Homebrew.",
            tap.full()
        );
    }
    let remote = url.map_or_else(|| tap.remote(), str::to_owned);
    if !quiet {
        ui::ohai(&format!("Tapping {}", tap.full()));
    }
    let parent = dir.parent().context("a tap path has no parent")?;
    std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    if let Err(error) = crate::git::clone(&remote, &dir) {
        let _ = std::fs::remove_dir_all(&dir);
        bail!(
            "could not clone {remote}: {error:#}.\nCheck that the repository exists and is public, or pass its URL: fm tap {} <url>",
            tap.full()
        );
    }
    crate::completions::link_tap(paths, tap, quiet)?;
    if !quiet {
        let formulae = rb_files(&formula_dir(&dir), true).len();
        let casks = rb_files(&dir.join("Casks"), true).len();
        crate::ui::say(format_args!(
            "Tapped {formulae} formula{} and {casks} cask{}.",
            if formulae == 1 { "" } else { "e" },
            if casks == 1 { "" } else { "s" }
        ));
    }
    Ok(true)
}

/// Remove a tap. Refuses while formulae or casks from it are installed,
/// unless `force`.
pub fn untap(paths: &Paths, tap: &TapName, force: bool) -> Result<()> {
    let dir = tap.path(paths);
    if !dir.is_dir() {
        bail!(
            "No available tap {}.\nRun `fm tap` to list the taps that are installed",
            tap.full()
        );
    }
    if !force {
        let full = tap.full();
        let installed: Vec<String> = cellar::installed_formulae(paths)
            .into_iter()
            .filter(|name| {
                cellar::current_keg(paths, name)
                    .and_then(|keg| keg.receipt())
                    .is_some_and(|receipt| receipt.tap() == Some(full.as_str()))
            })
            .collect();
        if !installed.is_empty() {
            bail!(
                "Refusing to untap {full} because it contains the following installed formulae:\n  {}\nUninstall them first, or run `fm untap --force {full}`",
                installed.join("\n  ")
            );
        }
    }
    let files = rb_files(&formula_dir(&dir), true).len() + rb_files(&dir.join("Casks"), true).len();
    crate::completions::unlink_tap(paths, tap);
    std::fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
    if let Some(user_dir) = dir.parent() {
        let _ = std::fs::remove_dir(user_dir);
    }
    crate::ui::say(format_args!(
        "Untapping {}...\nUntapped {files} formulae and casks.",
        tap.full()
    ));
    Ok(())
}

/// brew's formula directory: `Formula/`, then `HomebrewFormula/`, then the root.
fn formula_dir(tap_dir: &Path) -> PathBuf {
    ["Formula", "HomebrewFormula"]
        .iter()
        .map(|dir| tap_dir.join(dir))
        .find(|dir| dir.is_dir())
        .unwrap_or_else(|| tap_dir.to_path_buf())
}

/// `*.rb` files under `dir` (recursively unless it is the tap root).
fn rb_files(dir: &Path, recursive: bool) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&current) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                if recursive && !entry.file_name().to_string_lossy().starts_with('.') {
                    stack.push(path);
                }
            } else if path.extension().is_some_and(|ext| ext == "rb") {
                out.push(path);
            }
        }
    }
    out
}

pub fn find_formula_file(paths: &Paths, tap: &TapName, name: &str) -> Option<PathBuf> {
    let dir = tap.path(paths);
    let formula_dir = formula_dir(&dir);
    let recursive = formula_dir != dir;
    rb_files(&formula_dir, recursive).into_iter().find(|path| {
        path.file_stem()
            .is_some_and(|stem| stem.eq_ignore_ascii_case(name))
    })
}

pub fn find_cask_file(paths: &Paths, tap: &TapName, token: &str) -> Option<PathBuf> {
    rb_files(&tap.path(paths).join("Casks"), true)
        .into_iter()
        .find(|path| {
            path.file_stem()
                .is_some_and(|stem| stem.eq_ignore_ascii_case(token))
        })
}

fn stems(files: Vec<PathBuf>) -> Vec<String> {
    let mut names: Vec<String> = files
        .iter()
        .filter_map(|path| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
        })
        .collect();
    names.sort();
    names
}

/// Names of the tap's formulae.
pub fn formula_names(paths: &Paths, tap: &TapName) -> Vec<String> {
    let dir = tap.path(paths);
    let formula_dir = formula_dir(&dir);
    let recursive = formula_dir != dir;
    stems(rb_files(&formula_dir, recursive))
}

/// Tokens of the tap's casks.
pub fn cask_names(paths: &Paths, tap: &TapName) -> Vec<String> {
    stems(rb_files(&tap.path(paths).join("Casks"), true))
}

/// Names of the tap's external commands (`cmd/brew-<name>` or `cmd/<name>.rb`).
pub fn command_names(paths: &Paths, tap: &TapName) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(tap.path(paths).join("cmd"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let stem = name.strip_suffix(".rb").unwrap_or(&name);
            (name.ends_with(".rb") || name.starts_with("brew-"))
                .then(|| stem.trim_start_matches("brew-").to_owned())
        })
        .collect();
    names.sort();
    names
}

/// The `ferment-rb` view of this machine.
pub fn host(config: &Config) -> ferment_rb::Host {
    host_for(&config.platform)
}

/// The interpreter's view of a platform.
pub fn host_for(platform: &crate::config::Platform) -> ferment_rb::Host {
    ferment_rb::Host {
        os: match platform.os {
            Os::Macos => ferment_rb::Os::Macos,
            Os::Linux => ferment_rb::Os::Linux,
        },
        arch: match platform.arch {
            Arch::Arm64 => ferment_rb::Arch::Arm64,
            Arch::X86_64 => ferment_rb::Arch::X86_64,
        },
        macos_version: platform.macos_version,
        avx2: {
            #[cfg(target_arch = "x86_64")]
            let avx2 = std::arch::is_x86_feature_detected!("avx2");
            #[cfg(not(target_arch = "x86_64"))]
            let avx2 = false;
            avx2
        },
        rosetta: false,
    }
}

/// A formula loaded from a tap.
pub struct TapFormula {
    pub tap: TapName,
    pub name: String,
    pub file: PathBuf,
    pub def: ferment_rb::FormulaDef,
    pub record: Value,
}

/// `(alias, formula)` pairs from the tap's `Aliases/` symlinks.
fn alias_table(paths: &Paths, tap: &TapName) -> Vec<(String, String)> {
    std::fs::read_dir(tap.path(paths).join("Aliases"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let target = std::fs::read_link(entry.path()).ok()?;
            let formula = target.file_stem()?.to_string_lossy().into_owned();
            Some((entry.file_name().to_string_lossy().into_owned(), formula))
        })
        .collect()
}

/// The tap's aliases of `name`, sorted.
pub fn tap_aliases(paths: &Paths, tap: &TapName, name: &str) -> Vec<String> {
    let mut aliases: Vec<String> = alias_table(paths, tap)
        .into_iter()
        .filter(|(_, formula)| formula == name)
        .map(|(alias, _)| alias)
        .collect();
    aliases.sort();
    aliases
}

/// `(old, new)` pairs from the tap's `formula_renames.json`.
fn renames(paths: &Paths, tap: &TapName) -> Vec<(String, String)> {
    std::fs::read(tap.path(paths).join("formula_renames.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Map<String, Value>>(&bytes).ok())
        .into_iter()
        .flatten()
        .filter_map(|(old, new)| Some((old, new.as_str()?.to_owned())))
        .collect()
}

/// Earlier names of `name` in the tap's `formula_renames.json`.
pub fn tap_oldnames(paths: &Paths, tap: &TapName, name: &str) -> Vec<String> {
    renames(paths, tap)
        .into_iter()
        .filter(|(_, new)| new == name)
        .map(|(old, _)| old)
        .collect()
}

/// `user/repo/name` of every tapped third-party formula called `name`, so
/// a short name resolves to a tap formula when homebrew/core lacks it.
/// Aliases (`Aliases/`) and old names (`formula_renames.json`) resolve to
/// the formula they stand for.
pub fn find_in_taps(paths: &Paths, name: &str) -> Vec<String> {
    installed_taps(paths)
        .into_iter()
        .filter(|tap| !tap.is_official())
        .filter_map(|tap| {
            let found = if find_formula_file(paths, &tap, name).is_some() {
                Some(name.to_owned())
            } else {
                alias_table(paths, &tap)
                    .into_iter()
                    .chain(renames(paths, &tap))
                    .find(|(from, _)| from == name)
                    .map(|(_, to)| to)
            };
            found.map(|formula| format!("{}/{formula}", tap.full()))
        })
        .collect()
}

/// The commit a tap's git checkout is at (`.git/HEAD`, following one ref
/// through loose refs or `packed-refs`), like brew's `tap_git_head`.
pub fn git_head(tap_dir: &Path) -> Option<String> {
    let git = tap_dir.join(".git");
    let head = std::fs::read_to_string(git.join("HEAD")).ok()?;
    let head = head.trim();
    let Some(reference) = head.strip_prefix("ref: ") else {
        return Some(head.to_owned());
    };
    if let Ok(sha) = std::fs::read_to_string(git.join(reference)) {
        return Some(sha.trim().to_owned());
    }
    std::fs::read_to_string(git.join("packed-refs"))
        .ok()?
        .lines()
        .find_map(|line| {
            let (sha, name) = line.split_once(' ')?;
            (name == reference).then(|| sha.to_owned())
        })
}

/// A tap package that ferment cannot install yet: it builds from source or
/// uses Ruby that ferment's interpreter does not run yet (ExecPlan fm-0012).
#[derive(Debug)]
pub struct NotYetSupported {
    pub full_name: String,
    pub reason: String,
}

impl std::fmt::Display for NotYetSupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} cannot be installed by this version of ferment: {}.\nferment does not yet implement this part of Homebrew's formula language. Update ferment with `fm self-update` and try again, or report the formula",
            self.full_name, self.reason
        )
    }
}

impl std::error::Error for NotYetSupported {}

/// Load `user/repo/name`, tapping `user/repo` first when needed.
pub fn load_formula(config: &Config, full_name: &str, quiet: bool) -> Result<TapFormula> {
    let (tap_name, name) = split_full_name(full_name)
        .ok_or_else(|| anyhow!("{full_name} is not a tap formula name. Use user/repo/formula, for example racetozero/tap/ferment"))?;
    tap(&config.paths, &tap_name, None, quiet)?;
    let file = find_formula_file(&config.paths, &tap_name, &name).ok_or_else(|| {
        anyhow!("No available formula with the name \"{full_name}\".\nThe tap {} has no Formula/{name}.rb", tap_name.full())
    })?;
    crate::trust::require(&config.paths, crate::trust::Kind::Formula, &tap_name, &name)?;
    let source =
        std::fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))?;
    let tap_root = tap_name.path(&config.paths);
    let def = ferment_rb::load_formula_file(&source, &file, &tap_root, &name, &host(config))
        .map_err(|error| {
            if matches!(
                error.kind,
                ferment_rb::ErrorKind::Unsupported | ferment_rb::ErrorKind::Syntax
            ) {
                anyhow::Error::new(NotYetSupported {
                    full_name: format!("{}/{name}", tap_name.full()),
                    reason: format!("{} {error}", file.display()),
                })
            } else {
                anyhow!("{} ({}): {error}", full_name, file.display())
            }
        })?;
    let mut record = def.to_api_record();
    if let Some(object) = record.as_object_mut() {
        let aliases = tap_aliases(&config.paths, &tap_name, &name);
        if !aliases.is_empty() {
            object.insert("aliases".into(), aliases.into());
        }
        let oldnames = tap_oldnames(&config.paths, &tap_name, &name);
        if !oldnames.is_empty() {
            object.insert("oldnames".into(), oldnames.into());
        }
        // brew's local_patch_checksums: sha256 of each `file` patch in the tap.
        let root = tap_name.path(&config.paths);
        let mut sums = serde_json::Map::new();
        for patch in object
            .get("stable_patches")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(file) = patch.get("file").and_then(Value::as_str)
                && let Ok(bytes) = std::fs::read(root.join(file))
            {
                let sum = crate::sha256_hex(&bytes);
                sums.insert(file.to_owned(), Value::String(sum));
            }
        }
        if !sums.is_empty() {
            object.insert("local_patch_checksums".into(), Value::Object(sums));
        }
    }
    Ok(TapFormula {
        tap: tap_name,
        name,
        file,
        def,
        record,
    })
}

/// Core dependencies of a tap formula, runtime only.
pub fn runtime_dependency_names(record: &Value, platform: &crate::config::Platform) -> Vec<String> {
    dependency_names(record, platform, false)
}

/// Build dependencies of a tap formula (`depends_on "x" => :build`).
pub fn build_dependency_names(record: &Value, platform: &crate::config::Platform) -> Vec<String> {
    dependency_names(record, platform, true)
}

/// Runtime or build dependencies, with the `uses_from_macos` ones this
/// platform needs (all of them on Linux), as brew resolves them.
fn dependency_names(
    record: &Value,
    platform: &crate::config::Platform,
    build: bool,
) -> Vec<String> {
    let wanted = |tags: crate::api::DepTags| {
        if build {
            tags.has(crate::api::DepTags::BUILD)
        } else {
            tags.is_runtime()
        }
    };
    let mut names: Vec<String> = record
        .get("stable_dependencies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(crate::api::parse_dependency)
        .filter(|dep| wanted(dep.tags) && !dep.name.starts_with(':'))
        .map(|dep| dep.name)
        .collect();
    for value in record
        .get("stable_uses_from_macos")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if let Some((name, tags, since)) = crate::api::parse_uses_from_macos(value)
            && wanted(tags)
            && crate::index::uses_from_macos_needed(platform, since.as_deref())
            && !names.contains(&name)
        {
            names.push(name);
        }
    }
    names
}

/// The dependencies a build sees (brew's `ENV.deps`): the formula's build
/// and runtime dependencies and the runtime dependencies of those, each
/// with its `opt` path and whether it is keg-only.
fn build_deps(config: &Config, formula: &TapFormula) -> Vec<crate::build::env::Dep> {
    let index = crate::store::open_index(config).ok();
    let runtime = runtime_dependency_names(&formula.record, &config.platform);
    let direct: Vec<(String, bool)> = runtime
        .iter()
        .map(|name| (name.clone(), true))
        .chain(
            build_dependency_names(&formula.record, &config.platform)
                .into_iter()
                .map(|name| (name, false)),
        )
        .collect();
    let mut out: Vec<crate::build::env::Dep> = Vec::new();
    let push =
        |name: &str, runtime: bool, keg_only: bool, out: &mut Vec<crate::build::env::Dep>| {
            let short = name.rsplit('/').next().unwrap_or(name).to_owned();
            if let Some(existing) = out.iter_mut().find(|dep| dep.name == short) {
                existing.runtime |= runtime;
                return;
            }
            out.push(crate::build::env::Dep {
                opt: config.paths.opt().join(&short),
                name: short,
                keg_only,
                runtime,
            });
        };
    for (name, runtime) in direct {
        let core = index
            .as_ref()
            .and_then(|index| index.resolve_formula(&name).map(|id| (index, id)));
        match core {
            Some((index, id)) => {
                let keg_only = index
                    .formula_record(id)
                    .is_ok_and(|record| record.is_keg_only_on(&config.platform));
                push(index.formula_name(id), runtime, keg_only, &mut out);
                for (dep, _) in crate::install::runtime_closure(index, id).unwrap_or_default() {
                    let keg_only = index
                        .formula_record(dep)
                        .is_ok_and(|record| record.is_keg_only_on(&config.platform));
                    push(index.formula_name(dep), runtime, keg_only, &mut out);
                }
            }
            None => push(&name, runtime, false, &mut out),
        }
    }
    out
}

/// brew's cache file name for a source download: `<name>--<version><ext>`.
fn source_file_name(name: &str, version: &str, url: &str) -> String {
    let last = url
        .rsplit('/')
        .next()
        .unwrap_or("source")
        .split(['?', '#'])
        .next()
        .unwrap_or("source");
    let ext = [".tar.gz", ".tar.xz", ".tar.bz2", ".tgz", ".zip", ".tar"]
        .iter()
        .find(|ext| last.ends_with(**ext))
        .copied()
        .unwrap_or("");
    format!("{name}--{version}{ext}")
}

/// What a git source checks out (brew's `ref_type` and `ref`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitRef {
    /// `tag`, `branch` or `revision`.
    kind: &'static str,
    name: String,
    /// `revision:` given with `tag:`: the commit the tag must resolve to.
    expect: Option<String>,
}

impl GitRef {
    /// brew's order: the first of `tag:`, `branch:`, `revision:`; else the
    /// `master` branch.
    pub fn from_specs(tag: Option<&str>, branch: Option<&str>, revision: Option<&str>) -> GitRef {
        let (kind, name) = match (tag, branch, revision) {
            (Some(tag), _, _) => ("tag", tag),
            (None, Some(branch), _) => ("branch", branch),
            (None, None, Some(revision)) => ("revision", revision),
            (None, None, None) => ("branch", "master"),
        };
        GitRef {
            kind,
            name: name.to_owned(),
            expect: revision.filter(|_| kind == "tag").map(str::to_owned),
        }
    }
}

/// brew's GitDownloadStrategy: clone (or update) `url` into
/// `<cache>/<name>--git`, check out the ref, update submodules, and check
/// that a tag resolves to the formula's `revision:`.
fn fetch_git(config: &Config, name: &str, url: &str, git_ref: GitRef) -> Result<PathBuf> {
    let cache = config.paths.cache.join(format!("{name}--git"));
    let git = |args: &[&str], dir: Option<&Path>| -> Result<String> {
        let mut command = crate::http::git_command(&config.paths);
        command.args(args);
        if let Some(dir) = dir {
            command.current_dir(dir);
        }
        let output = command.output().context(
            "run git. Install git (Xcode Command Line Tools on macOS, the git package on Linux) and try again",
        )?;
        if !output.status.success() {
            bail!(
                "`git {}` failed for {url}: {}",
                args.join(" "),
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    };
    let reference = git_ref.name.as_str();
    ui::ohai(&format!("Cloning {url}"));
    let valid = cache.join(".git").is_dir() && git(&["status", "-s"], Some(&cache)).is_ok();
    if valid {
        let refspec = match git_ref.kind {
            "branch" => format!("+refs/heads/{reference}:refs/remotes/origin/{reference}"),
            "tag" => format!("+refs/tags/{reference}:refs/tags/{reference}"),
            _ => "+refs/heads/*:refs/remotes/origin/*".to_owned(),
        };
        git(&["config", "remote.origin.url", url], Some(&cache))?;
        git(&["config", "remote.origin.fetch", &refspec], Some(&cache))?;
        git(
            &["config", "remote.origin.tagOpt", "--no-tags"],
            Some(&cache),
        )?;
        let commit = format!("{reference}^{{commit}}");
        let have = git(
            &["rev-parse", "-q", "--verify", "--end-of-options", &commit],
            Some(&cache),
        )
        .is_ok();
        if git_ref.kind == "branch" || !have {
            let mut args = vec!["fetch", "--no-recurse-submodules", "origin"];
            if cache.join(".git/shallow").exists() {
                args.push("--unshallow");
            }
            git(&args, Some(&cache))?;
        }
    } else {
        if cache.exists() {
            std::fs::remove_dir_all(&cache)
                .with_context(|| format!("remove the invalid repository {}", cache.display()))?;
        }
        std::fs::create_dir_all(&config.paths.cache)?;
        let target = cache.to_string_lossy().into_owned();
        let mut args = vec!["clone", "--no-recurse-submodules"];
        if git_ref.kind != "revision" {
            args.extend(["--branch", reference]);
        }
        args.extend([
            "--config",
            "advice.detachedHead=false",
            "--config",
            "core.fsmonitor=false",
            "--end-of-options",
            url,
            &target,
        ]);
        git(&args, None)?;
    }
    git(
        &["checkout", "--no-recurse-submodules", "-f", reference, "--"],
        Some(&cache),
    )?;
    let reset = match git_ref.kind {
        "branch" => format!("origin/{reference}"),
        _ => reference.to_owned(),
    };
    git(
        &["reset", "--no-recurse-submodules", "--hard", &reset, "--"],
        Some(&cache),
    )?;
    if cache.join(".gitmodules").exists() {
        git(
            &["submodule", "foreach", "--recursive", "git submodule sync"],
            Some(&cache),
        )?;
        git(
            &["submodule", "update", "--init", "--recursive"],
            Some(&cache),
        )?;
    }
    if let Some(expected) = &git_ref.expect {
        let actual = git(&["rev-parse", "-q", "--verify", "HEAD"], Some(&cache))?;
        if !actual.is_empty() && actual != *expected {
            bail!(
                "{reference} should be {expected}\nbut is actually {actual}\nThe tag moved upstream; the tap must update the formula's revision"
            );
        }
    }
    Ok(cache)
}

/// Copy a checkout (with its `.git`) into a build directory, as brew's
/// directory unpack strategy does.
fn stage_git(checkout: &Path, into: &Path) -> Result<()> {
    std::fs::create_dir_all(into)?;
    let status = Command::new("cp")
        .arg("-pR")
        .arg(format!("{}/.", checkout.display()))
        .arg(into)
        .status()
        .context("run cp")?;
    if !status.success() {
        bail!(
            "could not copy {} to {} ({status})",
            checkout.display(),
            into.display()
        );
    }
    Ok(())
}

/// Download (or reuse) a source archive and verify its sha256.
fn fetch_source(
    config: &Config,
    name: &str,
    version: &str,
    url: &str,
    sha256: Option<&str>,
) -> Result<PathBuf> {
    fetch_url(config, url, &source_file_name(name, version, url), sha256)
}

/// Download (or reuse) `url` as the cache file `file_name` and verify its sha256.
fn fetch_url(config: &Config, url: &str, file_name: &str, sha256: Option<&str>) -> Result<PathBuf> {
    let file_name = file_name.to_owned();
    let cache = crate::download::cache_path(config, url, &file_name);
    let check = |path: &Path| -> Result<bool> {
        let Some(expected) = sha256 else {
            return Ok(true);
        };
        let bytes = std::fs::read(path)?;
        let actual = crate::sha256_hex(&bytes);
        Ok(actual == expected)
    };
    if cache.is_file() && check(&cache)? {
        return Ok(cache);
    }
    std::fs::create_dir_all(config.paths.downloads())?;
    let runtime = crate::runtime()?;
    let bytes = runtime.block_on(async {
        let client = crate::http::client()?;
        let response = client
            .get(url)
            .send()
            .await
            .with_context(|| format!("download {url}"))?;
        let response = response
            .error_for_status()
            .with_context(|| format!("download {url}"))?;
        anyhow::Ok(
            response
                .bytes()
                .await
                .with_context(|| format!("read {url}"))?,
        )
    })?;
    crate::store::write_atomic(&cache, &bytes)?;
    if !check(&cache)? {
        let _ = std::fs::remove_file(&cache);
        bail!(
            "SHA256 mismatch for {url}. The formula's sha256 does not match the download; the tap may be out of date (run `fm update`) or the file was changed in transit"
        );
    }
    let link = config.paths.cache.join(&file_name);
    let _ = std::fs::remove_file(&link);
    let _ = std::os::unix::fs::symlink(
        Path::new("downloads").join(cache.file_name().unwrap_or_default()),
        &link,
    );
    Ok(cache)
}

/// Unpack a source archive into `dir` and return the build directory:
/// the single top-level directory if there is exactly one, else `dir`.
/// `url` names a bare (non-archive) download: brew stages it under the
/// URL's basename without query or fragment.
fn unpack_source(archive: &Path, dir: &Path, url: &str) -> Result<PathBuf> {
    let name = archive.to_string_lossy();
    let status = if name.ends_with(".zip") {
        // Native, so Linux needs no `unzip` (brew installs one as a dependency).
        let file =
            std::fs::File::open(archive).with_context(|| format!("open {}", archive.display()))?;
        zip::ZipArchive::new(file)
            .and_then(|mut zip| zip.extract(dir))
            .with_context(|| format!("extract the zip archive {}", archive.display()))?;
        Ok(std::process::ExitStatus::default())
    } else if [".tar.gz", ".tgz", ".tar.xz", ".tar.bz2", ".tar"]
        .iter()
        .any(|ext| name.ends_with(ext))
    {
        if cfg!(target_os = "macos") {
            Command::new("tar")
                .arg("-xf")
                .arg(archive)
                .arg("-C")
                .arg(dir)
                .status()
        } else {
            // Linux need not have the xz or bzip2 programs tar runs.
            crate::unpack::extract_tar(archive, dir)?;
            Ok(std::process::ExitStatus::default())
        }
    } else {
        // A bare file (for example a single binary download).
        let basename = url
            .split(['?', '#'])
            .next()
            .unwrap_or(url)
            .trim_end_matches('/')
            .rsplit('/')
            .next()
            .filter(|name| !name.is_empty() && *name != "." && *name != "..")
            .unwrap_or("download");
        let target = dir.join(basename);
        std::fs::copy(archive, &target)?;
        return Ok(dir.to_path_buf());
    }
    .with_context(|| format!("run the extractor for {}", archive.display()))?;
    if !status.success() {
        bail!("could not extract {} ({status})", archive.display());
    }
    Ok(only_directory(dir))
}

/// The single top-level directory of `dir` (ignoring `__MACOSX`) if there is
/// exactly one, else `dir`: brew's build directory rule.
fn only_directory(dir: &Path) -> PathBuf {
    let entries: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_name() != "__MACOSX")
        .collect();
    match entries.as_slice() {
        [only] if only.file_type().is_ok_and(|kind| kind.is_dir()) => only.path(),
        _ => dir.to_path_buf(),
    }
}

/// Download, unpack and relocate the tap formula's bottle into a staging
/// directory, then move it to `keg`. Returns the files relocation changed.
/// The download job for a tap formula's bottle (brew's URL and file naming).
fn tap_bottle_job(
    config: &Config,
    formula: &TapFormula,
    pkg_version: &str,
    sha256: &str,
) -> Result<crate::download::BottleJob> {
    let record = &formula.record;
    let tag = record
        .get("bottle_tag")
        .and_then(Value::as_str)
        .map(|tag| tag.trim_start_matches(':').to_owned())
        .unwrap_or_else(|| config.platform.bottle_tag());
    let rebuild = record
        .get("bottle_rebuild")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let root = record
        .get("bottle_root_url")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            std::env::var("HOMEBREW_BOTTLE_DOMAIN")
                .ok()
                .filter(|d| !d.is_empty())
        })
        .unwrap_or_else(|| crate::download::DEFAULT_BOTTLE_DOMAIN.to_owned());
    let cellar = record.get("bottle_cellar").and_then(Value::as_str);
    let build_prefix = crate::install::foreign_build_prefix(config, &formula.name, cellar)?;
    Ok(crate::download::BottleJob {
        name: formula.name.clone(),
        pkg_version: pkg_version.to_owned(),
        sha256: sha256.to_owned(),
        urls: vec![ferment_rb::bottle_url(
            &root,
            &formula.name,
            pkg_version,
            &tag,
            rebuild,
            sha256,
        )],
        manifest: None,
        verify: false,
        file_name: format!(
            "{}--{pkg_version}.{tag}.bottle{}.tar.gz",
            formula.name,
            if rebuild > 0 {
                format!(".{rebuild}")
            } else {
                String::new()
            }
        ),
        extra_needles: build_prefix.clone().into_iter().collect(),
        store_key: None,
    })
}

/// Where the tap formula's bottle (or, without one, its source download) is
/// cached, as `fm --cache user/repo/name` prints it.
pub fn cache_path(config: &Config, formula: &TapFormula) -> Option<PathBuf> {
    let version = formula
        .record
        .get("stable_version")
        .and_then(Value::as_str)?;
    let pkg_version = match formula.record.get("revision").and_then(Value::as_u64) {
        Some(revision) if revision > 0 => format!("{version}_{revision}"),
        _ => version.to_owned(),
    };
    if let Some(sha256) = formula
        .record
        .get("bottle_checksum")
        .and_then(Value::as_str)
    {
        let job = tap_bottle_job(config, formula, &pkg_version, sha256).ok()?;
        return Some(crate::download::cache_path(
            config,
            job.urls.first()?,
            &job.file_name,
        ));
    }
    let url = formula.def.source_url()?;
    Some(crate::download::cache_path(
        config,
        url,
        &source_file_name(&formula.name, version, url),
    ))
}

fn pour_bottle(
    config: &Config,
    formula: &TapFormula,
    pkg_version: &str,
    sha256: &str,
    keg: &Keg,
    quiet: bool,
) -> Result<Vec<String>> {
    let record = &formula.record;
    let cellar = record.get("bottle_cellar").and_then(Value::as_str);
    let build_prefix = crate::install::foreign_build_prefix(config, &formula.name, cellar)?;
    let job = tap_bottle_job(config, formula, pkg_version, sha256)?;
    let staging_root = crate::install::staging_root(&config.paths);
    std::fs::create_dir_all(&staging_root).with_context(|| {
        format!(
            "create the staging directory {}. Check that you own {}",
            staging_root.display(),
            config.paths.prefix.display()
        )
    })?;
    let staging = tempfile::Builder::new()
        .prefix(&format!("ferment-{}-{}-", std::process::id(), formula.name))
        .tempdir_in(&staging_root)
        .with_context(|| format!("create a staging directory in {}", staging_root.display()))?;
    let staged = crate::download::fetch_all_cached_first(
        config,
        vec![job.clone()],
        staging.path(),
        &mut crate::cask::fetch::Queue::default(),
        |_, _| {},
    )?
    .into_iter()
    .next()
    .ok_or_else(|| anyhow!("{}: the bottle download returned nothing", formula.name))??;
    if !quiet {
        ui::ohai(&format!("Pouring {}", job.file_name));
    }
    crate::install::linux_global_setup(config)?;
    let deps: Vec<String> = runtime_dependency_names(record, &config.platform)
        .into_iter()
        .map(|dep| dep.rsplit('/').next().unwrap_or(&dep).to_owned())
        .collect();
    let pairs = crate::relocate::replacements(config, &deps);
    let changed = match &staged.source {
        crate::download::Source::Store { changed } => changed.clone(),
        crate::download::Source::Unpacked(unpacked) => crate::relocate::relocate(
            config,
            &crate::relocate::KegRelocation {
                keg: &staged.keg_dir,
                name: &formula.name,
                candidates: &crate::install::keg_relative(&unpacked.candidates),
                pairs: &pairs,
                skip_linkage: crate::install::skips_linkage(config, cellar, staged.tab.as_ref()),
                build_prefix: build_prefix
                    .map(|built| (built, config.paths.prefix.to_string_lossy().into_owned())),
            },
        )?,
    };
    if let Some(parent) = keg.path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    std::fs::rename(&staged.keg_dir, &keg.path).with_context(|| {
        format!(
            "move {} into {}",
            staged.keg_dir.display(),
            keg.path.display()
        )
    })?;
    Ok(changed)
}

/// Why a tap formula must be installed by brew, when its record already
/// shows it: no bottle for this host, and build dependencies.
pub fn not_yet_supported(formula: &TapFormula) -> Option<NotYetSupported> {
    if formula.record.get("bottle_checksum").is_some() {
        return None;
    }
    let full_name = format!("{}/{}", formula.tap.full(), formula.name);
    let Some(url) = formula
        .record
        .pointer("/stable_url_args/0")
        .and_then(Value::as_str)
    else {
        return Some(NotYetSupported {
            full_name,
            reason: "it has no stable version (only HEAD)".into(),
        });
    };
    // ferment downloads sources over HTTP only; brew's strategy detector also
    // treats `.git` and `git://` URLs as git checkouts.
    let using = formula
        .record
        .pointer("/stable_url_args/1/:using")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| {
            (url.ends_with(".git") || url.starts_with("git://") || url.starts_with("git+"))
                .then(|| ":git".to_owned())
        })
        .filter(|using| !matches!(using.as_str(), ":curl" | ":homebrew_curl" | ":git"));
    using.map(|using| NotYetSupported {
        full_name,
        reason: format!("its source downloads with `using: {using}`"),
    })
}

/// Repair the two hunk defects GNU patch tolerates: a line that is empty or
/// starts with a tab is a context line whose leading space was eaten
/// (editors strip it from blank lines), and a hunk that ends before its
/// `@@` header's line counts is cut short. Lines are counted from each `@@`
/// header so text outside hunks is left alone.
fn restore_eaten_context(text: &[u8]) -> Vec<u8> {
    /// One `@@ -a,b +c,d @@ ...` hunk being read: where its header starts
    /// in the output, the counts the header claims, and the lines seen.
    struct Hunk {
        at: usize,
        from: usize,
        to: usize,
        rest: Vec<u8>,
        old: usize,
        new: usize,
        seen_old: usize,
        seen_new: usize,
    }
    fn parse_range(range: &[u8]) -> Option<(usize, usize)> {
        let range = std::str::from_utf8(range).ok()?;
        Some(match range.split_once(',') {
            Some((start, lines)) => (start.parse().ok()?, lines.parse().ok()?),
            None => (range.parse().ok()?, 1),
        })
    }
    // A hunk that ended early gets the counts of the lines it has.
    fn close(out: &mut Vec<u8>, hunk: Hunk) {
        if hunk.seen_old == hunk.old && hunk.seen_new == hunk.new {
            return;
        }
        let body = out.split_off(hunk.at);
        let header_end = body
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(body.len(), |end| end + 1);
        out.extend_from_slice(
            format!(
                "@@ -{},{} +{},{} @@",
                hunk.from, hunk.seen_old, hunk.to, hunk.seen_new
            )
            .as_bytes(),
        );
        out.extend_from_slice(&hunk.rest);
        out.push(b'\n');
        out.extend_from_slice(&body[header_end..]);
    }
    let mut out = Vec::with_capacity(text.len() + 64);
    let mut hunk: Option<Hunk> = None;
    for line in text.split_inclusive(|byte| *byte == b'\n') {
        let body = line.strip_suffix(b"\n").unwrap_or(line);
        let body = body.strip_suffix(b"\r").unwrap_or(body);
        if let Some(current) = &mut hunk {
            let (old, new) = match body.first() {
                Some(b'-') => (1, 0),
                Some(b'+') => (0, 1),
                Some(b' ') => (1, 1),
                Some(b'\\') => (0, 0),
                None | Some(b'\t') => {
                    out.push(b' ');
                    (1, 1)
                }
                Some(_) => (usize::MAX, usize::MAX),
            };
            if old != usize::MAX {
                current.seen_old += old;
                current.seen_new += new;
                out.extend_from_slice(line);
                if current.seen_old >= current.old && current.seen_new >= current.new {
                    close(&mut out, hunk.take().expect("a hunk is open"));
                }
                continue;
            }
            close(&mut out, hunk.take().expect("a hunk is open"));
        }
        let mut fields = body.splitn(4, |byte| *byte == b' ');
        if fields.next() == Some(b"@@")
            && let (Some(from), Some(to)) = (fields.next(), fields.next())
            && let (Some(from), Some(to)) = (from.strip_prefix(b"-"), to.strip_prefix(b"+"))
            && let (Some((from, old)), Some((to, new))) = (parse_range(from), parse_range(to))
        {
            let rest = fields
                .next()
                .and_then(|tail| tail.strip_prefix(b"@@"))
                .unwrap_or_default();
            hunk = Some(Hunk {
                at: out.len(),
                from,
                to,
                rest: rest.to_vec(),
                old,
                new,
                seen_old: 0,
                seen_new: 0,
            });
        }
        out.extend_from_slice(line);
    }
    if let Some(current) = hunk {
        close(&mut out, current);
    }
    out
}

/// `patch -g 0 -f -p<strip>` in `dir`, done natively: Linux need not have
/// `patch`. Like GNU patch, a hunk may move to another line and up to two
/// context lines at each end may differ (fuzz 2); a hunk that still does not
/// fit fails the whole patch, as `-f` makes patch exit non-zero.
fn apply_patch(dir: &Path, text: &[u8], strip: usize) -> Result<()> {
    use flickzeug::fs::{DirApplyOptions, FileOutcome, apply_patch_dir};
    // git's `rename from`/`rename to` names have no `a/` `b/` prefix, so for
    // a git diff let the parser drop the prefixes and strip one level less.
    let headers = text
        .split(|byte| *byte == b'\n')
        .filter(|line| line.starts_with(b"diff --git "));
    let (mut git, mut prefixed) = (0, 0);
    for line in headers {
        git += 1;
        prefixed += usize::from(line.starts_with(b"diff --git a/"));
    }
    let git_prefixed = strip >= 1 && git > 0 && git == prefixed;
    let parser = flickzeug::ParserConfig {
        strip_ab_prefix: git_prefixed,
        ..Default::default()
    };
    let text = restore_eaten_context(text);
    let patch = flickzeug::Patch::from_bytes_with_config(&text, parser)
        .context("the patch is not a unified diff. Report this to the tap")?;
    let mut options = DirApplyOptions {
        strip: if git_prefixed { strip - 1 } else { strip },
        write_rejects: false,
        ..Default::default()
    };
    options.apply_config.fuzzy_config.similarity_threshold = 1.0;
    let report = apply_patch_dir(dir, &patch, &options)
        .with_context(|| format!("patch the files in {}", dir.display()))?;
    for file in report {
        match file.outcome {
            FileOutcome::HunksRejected { rejected, .. } => bail!(
                "{rejected} hunk(s) do not apply to {}. The patch does not match this version of the source; report it to the tap",
                file.path.display()
            ),
            FileOutcome::AlreadyApplied => bail!(
                "{} already has the change. The patch does not match this version of the source; report it to the tap",
                file.path.display()
            ),
            // GNU patch also removes the directories that a deletion or a
            // rename empties.
            FileOutcome::Deleted | FileOutcome::Renamed { .. } => {
                for parent in file.path.ancestors().skip(1) {
                    if parent == dir || std::fs::remove_dir(parent).is_err() {
                        break;
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

/// Apply the formula's `stable_patches` to the unpacked source like brew's
/// `Patch.apply`: `patch -g 0 -f -p<strip>` in the source (or its
/// `directory`), with `@@HOMEBREW_PREFIX@@` replaced. External patches are
/// downloaded and checked; `:DATA` comes after `__END__` in the formula.
fn apply_patches(
    config: &Config,
    formula: &TapFormula,
    build_dir: &Path,
    quiet: bool,
) -> Result<()> {
    let patches = formula
        .record
        .get("stable_patches")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let prefix = config.paths.prefix.to_string_lossy().into_owned();
    for (index, patch) in patches.iter().enumerate() {
        let text = |key: &str| patch.get(key).and_then(Value::as_str);
        let strip = text("strip").unwrap_or("p1");
        let dir = match text("directory") {
            Some(sub) if sub.split('/').any(|part| part == "..") || sub.starts_with('/') => bail!(
                "{}: the patch directory {sub} escapes the staged source tree. Report this to the tap",
                formula.name
            ),
            Some(sub) => build_dir.join(sub),
            None => build_dir.to_path_buf(),
        };
        let mut texts: Vec<(String, String)> = Vec::new();
        if let Some(url) = text("url") {
            let file_name = format!(
                "{}--patch--{index}--{}",
                formula.name,
                url.rsplit('/').next().unwrap_or("patch")
            );
            let file = fetch_url(config, url, &file_name, text("sha256"))?;
            let apply: Vec<String> = patch
                .get("apply")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
            let archive = [".tar.gz", ".tgz", ".tar.xz", ".tar.bz2", ".tar", ".zip"]
                .iter()
                .any(|ext| url.split(['?', '#']).next().unwrap_or(url).ends_with(ext));
            if archive {
                let unpacked = tempfile::tempdir_in(&config.paths.temp)?;
                let root = unpack_source(&file, unpacked.path(), url)?;
                let names = if apply.is_empty() {
                    let entries: Vec<_> = std::fs::read_dir(&root)?.flatten().collect();
                    match entries.as_slice() {
                        [only] if only.path().is_file() => {
                            vec![only.file_name().to_string_lossy().into_owned()]
                        }
                        _ => bail!(
                            "{}: the patch archive {url} must hold exactly one file, or the patch block must list `apply` files",
                            formula.name
                        ),
                    }
                } else {
                    apply
                };
                for name in names {
                    let contents = std::fs::read_to_string(root.join(&name))
                        .with_context(|| format!("read the patch {name} from {url}"))?;
                    texts.push((name, contents));
                }
            } else {
                let name = url.rsplit('/').next().unwrap_or(url).to_owned();
                texts.push((
                    name,
                    std::fs::read_to_string(&file)
                        .with_context(|| format!("read the patch {url}"))?,
                ));
            }
        } else if let Some(file) = text("file") {
            // brew's LocalPatch: a relative path inside the tap repository.
            let relative = Path::new(file);
            if relative.is_absolute()
                || relative
                    .components()
                    .any(|part| matches!(part, std::path::Component::ParentDir))
            {
                bail!(
                    "{}: the patch file {file} is not a relative path inside the tap. Report this to the tap",
                    formula.name
                );
            }
            let root = formula.tap.path(&config.paths);
            let path = root.join(relative);
            let real = std::fs::canonicalize(&path).with_context(|| {
                format!("{}: find the patch file {}", formula.name, path.display())
            })?;
            if !real.starts_with(std::fs::canonicalize(&root).unwrap_or(root.clone())) {
                bail!(
                    "{}: the patch file {file} resolves outside the tap",
                    formula.name
                );
            }
            let contents = std::fs::read_to_string(&real)
                .with_context(|| format!("read the patch file {}", real.display()))?;
            texts.push((file.trim_start_matches("Patches/").to_owned(), contents));
        } else if let Some(content) = text("content") {
            texts.push(("patch".into(), content.to_owned()));
        } else {
            let source = std::fs::read_to_string(&formula.file)?;
            let data = source
                .split_once("\n__END__\n")
                .map(|(_, data)| data.to_owned())
                .ok_or_else(|| {
                    anyhow!(
                        "{}: `patch :DATA` but the formula has no `__END__` section",
                        formula.name
                    )
                })?;
            texts.push(("DATA".into(), data));
        }
        for (name, contents) in texts {
            if !quiet {
                ui::ohai(&format!("Applying {name}"));
            }
            let strip_count: usize = strip
                .strip_prefix('p')
                .and_then(|count| count.parse().ok())
                .ok_or_else(|| {
                    anyhow!(
                        "{}: the patch {name} has the strip level `{strip}`; it must be `p` and a number, such as `p1`. Report this to the tap",
                        formula.name
                    )
                })?;
            apply_patch(
                &dir,
                contents.replace("@@HOMEBREW_PREFIX@@", &prefix).as_bytes(),
                strip_count,
            )
            .with_context(|| format!("{}: apply the patch {name}", formula.name))?;
        }
    }
    Ok(())
}

/// Build the keg from the formula's source download with its `def install`.
fn build_with_ruby_subset(
    config: &Config,
    formula: &TapFormula,
    version: &str,
    context: &ferment_rb::InstallContext,
) -> Result<()> {
    let url = formula.def.source_url().ok_or_else(|| {
        anyhow!(
            "{} has no url for this platform ({})",
            formula.name,
            config.platform.bottle_tag()
        )
    })?;
    if let Some(needs) = not_yet_supported(formula) {
        return Err(anyhow::Error::new(needs));
    }
    let full_name = format!("{}/{}", formula.tap.full(), formula.name);
    let specs = formula.record.pointer("/stable_url_args/1");
    let spec = |key: &str| specs.and_then(|s| s.get(key)).and_then(Value::as_str);
    let is_git = spec(":using") == Some(":git")
        || (spec(":using").is_none()
            && (url.ends_with(".git") || url.starts_with("git://") || url.starts_with("git+")));
    std::fs::create_dir_all(&context.keg)
        .with_context(|| format!("create {}", context.keg.display()))?;
    let build_dir = if is_git {
        let checkout = fetch_git(
            config,
            &formula.name,
            url,
            GitRef::from_specs(spec(":tag"), spec(":branch"), spec(":revision")),
        )?;
        stage_git(&checkout, &context.build_dir)?;
        context.build_dir.clone()
    } else {
        let archive = fetch_source(
            config,
            &formula.name,
            version,
            url,
            formula.def.source_sha256(),
        )?;
        unpack_source(&archive, &context.build_dir, url)?
    };
    apply_patches(config, formula, &build_dir, false)?;
    // brew downloads every resource before the build; each is unpacked once
    // here and copied wherever `def install` stages it.
    let mut resources = Vec::new();
    // Outside the build directory, so `Dir["*"]` in the source never sees them.
    let resource_root = tempfile::Builder::new()
        .prefix(&format!("ferment-{}-resources-", formula.name))
        .tempdir_in(&config.paths.temp)
        .with_context(|| {
            format!(
                "create a resource directory in {}",
                config.paths.temp.display()
            )
        })?;
    for spec in formula.def.resources() {
        if let Some(reason) = &spec.unsupported {
            return Err(anyhow::Error::new(NotYetSupported {
                full_name: full_name.clone(),
                reason: format!("its resource {} uses {reason}", spec.name),
            }));
        }
        let git = spec.using.as_deref() == Some(":git")
            || (spec.using.is_none()
                && (spec.url.ends_with(".git") || spec.url.starts_with("git://")));
        if git {
            let checkout = fetch_git(
                config,
                &format!("{}--{}", formula.name, spec.name),
                &spec.url,
                GitRef::from_specs(
                    spec.tag.as_deref(),
                    spec.branch.as_deref(),
                    spec.revision.as_deref(),
                ),
            )?;
            let dir = resource_root.path().join(spec.name.replace('/', "_"));
            stage_git(&checkout, &dir)?;
            resources.push(ferment_rb::StagedResource {
                spec: spec.clone(),
                archive: checkout,
                dir,
            });
            continue;
        }
        if let Some(using) = spec
            .using
            .as_deref()
            .filter(|using| !matches!(*using, ":curl" | ":homebrew_curl" | "curl"))
        {
            return Err(anyhow::Error::new(NotYetSupported {
                full_name: full_name.clone(),
                reason: format!("its resource {} downloads with `using: {using}`", spec.name),
            }));
        }
        let file_name = source_file_name(
            &format!("{}--{}", formula.name, spec.name),
            &spec.version,
            &spec.url,
        );
        let archive = fetch_url(config, &spec.url, &file_name, spec.sha256.as_deref())
            .with_context(|| format!("download the resource {} of {}", spec.name, formula.name))?;
        let into = resource_root.path().join(spec.name.replace('/', "_"));
        std::fs::create_dir_all(&into).with_context(|| format!("create {}", into.display()))?;
        let dir = unpack_source(&archive, &into, &spec.url)
            .with_context(|| format!("unpack the resource {} of {}", spec.name, formula.name))?;
        resources.push(ferment_rb::StagedResource {
            spec: spec.clone(),
            archive,
            dir,
        });
    }
    // Like brew, `def install` runs in superenv: wrapper compilers, the
    // dependencies' paths and a private home, nothing else inherited.
    let shims = crate::build::env::shims_dir(config)?;
    let trap = config
        .paths
        .prefix
        .join("var/ferment/cmake/trap_fetchcontent_provider.cmake");
    if !trap.exists() {
        if let Some(parent) = trap.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(&trap, crate::build::CMAKE_FETCHCONTENT_TRAP)?;
    }
    let deps = build_deps(config, formula);
    let env = crate::build::env::build_environment(
        config,
        &crate::build::env::Target {
            name: &formula.name,
            keg: &context.keg,
            buildpath: &build_dir,
            deps: &deps,
        },
        &shims,
    )?;
    let context = ferment_rb::InstallContext {
        build_dir: build_dir.clone(),
        env,
        clean_env: true,
        prebuilt_only: false,
        resources,
        ..context.clone()
    };
    formula
        .def
        .run_fetch(&context)
        .map_err(|error| anyhow!("{}: `def fetch` failed: {error}", formula.name))?;
    formula.def.run_install(&context).map_err(|error| {
        if matches!(
            error.kind,
            ferment_rb::ErrorKind::NeedsBuild | ferment_rb::ErrorKind::Unsupported
        ) {
            anyhow::Error::new(NotYetSupported {
                full_name: full_name.clone(),
                reason: error.to_string(),
            })
        } else {
            anyhow!("{}: `def install` failed: {error}", formula.name)
        }
    })?;
    let skip_clean: Vec<String> = formula
        .record
        .get("skip_clean_paths")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    clean_keg(
        &context.keg,
        &formula.name,
        &skip_clean,
        !config.platform.is_macos(),
    )?;
    // Like brew, a linkage failure is reported and the install goes on.
    if let Err(error) =
        crate::build::linkage::fix_dynamic_linkage(config, &context.keg, &formula.name)
    {
        ui::warn(&format!(
            "Failed to fix install linkage of {}: {error:#}\nThe formula built, but you may encounter issues using it or linking other formulae against it.",
            formula.name
        ));
    }
    drop(resource_root);
    // brew copies top-level metafiles (README, LICENSE, ...) into the keg.
    if let Ok(entries) = std::fs::read_dir(&build_dir) {
        for entry in entries.flatten() {
            let is_meta = ferment_rb::is_metafile(&entry.file_name().to_string_lossy());
            if is_meta && entry.path().is_file() && !context.keg.join(entry.file_name()).exists() {
                let _ = std::fs::copy(entry.path(), context.keg.join(entry.file_name()));
            }
        }
    }
    Ok(())
}

/// brew's `Cleaner#clean` for a keg built by `def install`: files under
/// `bin`, `sbin` and `lib` become 0555 when executable (a `#!` script, an ELF
/// file on Linux, a Mach-O executable on macOS) and 0444 otherwise; `.la`,
/// `.tbd`, `perllocal.pod` and `.packlist` files, `lib/charset.alias` and
/// stray `info/**/dir` files are removed; Python `.dist-info` metadata names
/// brew as installer; empty directories and broken symlinks outside
/// `libexec` are pruned. `skip_clean` paths (keg-relative, or `:la`) stay.
fn clean_keg(keg: &Path, name: &str, skip: &[String], linux: bool) -> Result<()> {
    use std::os::unix::fs::PermissionsExt as _;
    let skipped = |path: &Path| {
        let relative = path.strip_prefix(keg).unwrap_or(path).to_string_lossy();
        skip.iter().any(|entry| *entry == relative)
            || (path.extension().is_some_and(|ext| ext == "la") && skip.iter().any(|e| e == ":la"))
    };
    let executable = |path: &Path| -> bool {
        let mut head = [0u8; 4096];
        let Ok(read) = std::fs::File::open(path).and_then(|mut f| {
            use std::io::Read as _;
            f.read(&mut head)
        }) else {
            return false;
        };
        let head = &head[..read];
        if head.starts_with(b"#!") {
            return true;
        }
        if linux {
            return head.starts_with(b"\x7fELF");
        }
        // Mach-O `MH_EXECUTE` (thin, or the first slice of a fat file).
        let u32_at = |data: &[u8], at: usize, big: bool| {
            data.get(at..at + 4).map(|b| {
                let b = [b[0], b[1], b[2], b[3]];
                if big {
                    u32::from_be_bytes(b)
                } else {
                    u32::from_le_bytes(b)
                }
            })
        };
        match u32_at(head, 0, true) {
            Some(0xcffa_edfe | 0xcefa_edfe) => u32_at(head, 12, false) == Some(2),
            Some(0xcafe_babe) => {
                let offset = u32_at(head, 16, true).unwrap_or(0) as u64;
                let mut slice = [0u8; 16];
                std::fs::File::open(path)
                    .and_then(|mut f| {
                        use std::io::{Read as _, Seek as _};
                        f.seek(std::io::SeekFrom::Start(offset))?;
                        f.read_exact(&mut slice)
                    })
                    .is_ok()
                    && u32_at(&slice, 12, false) == Some(2)
            }
            _ => false,
        }
    };
    let _ = std::fs::remove_file(keg.join("lib/charset.alias"));
    let walk = |root: &Path| -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            if skipped(&dir) {
                continue;
            }
            for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                match entry.file_type() {
                    Ok(kind) if kind.is_dir() => stack.push(path.clone()),
                    _ => {}
                }
                out.push(path);
            }
        }
        out
    };
    for top in ["bin", "sbin", "lib"] {
        for path in walk(&keg.join(top)) {
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() || meta.file_type().is_symlink() || skipped(&path) {
                continue;
            }
            let file_name = path.file_name().unwrap_or_default().to_string_lossy();
            let ext = path.extension().unwrap_or_default().to_string_lossy();
            if ext == "la"
                || ext == "tbd"
                || file_name == "perllocal.pod"
                || file_name == ".packlist"
            {
                std::fs::remove_file(&path)
                    .with_context(|| format!("remove {}", path.display()))?;
                continue;
            }
            let mode = if executable(&path) { 0o555 } else { 0o444 };
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
                .with_context(|| format!("set the mode of {}", path.display()))?;
        }
    }
    let own_info_dir = keg.join("share/info").join(name).join("dir");
    for path in walk(&keg.join("share/info")) {
        if path.file_name().is_some_and(|n| n == "dir")
            && path.is_file()
            && path != own_info_dir
            && !skipped(&path)
        {
            let _ = std::fs::remove_file(&path);
        }
    }
    for path in walk(keg) {
        if path.is_dir() || path.is_symlink() || skipped(&path) {
            continue;
        }
        if path
            .parent()
            .and_then(Path::extension)
            .is_some_and(|ext| ext == "dist-info")
        {
            match path.file_name().and_then(|n| n.to_str()) {
                Some("direct_url.json" | "RECORD") => {
                    let _ = std::fs::remove_file(&path);
                }
                Some("INSTALLER") => crate::store::write_atomic(&path, b"brew\n")?,
                _ => {}
            }
        }
    }
    // Prune empty directories (deepest first) and broken symlinks outside libexec.
    let libexec = keg.join("libexec");
    let mut entries: Vec<PathBuf> = walk(keg)
        .into_iter()
        .filter(|path| !path.starts_with(&libexec) && !skipped(path))
        .collect();
    entries.sort_by_key(|path| std::cmp::Reverse(path.components().count()));
    for path in entries {
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            if !path.exists() {
                let _ = std::fs::remove_file(&path);
            }
        } else if meta.is_dir() && std::fs::read_dir(&path).is_ok_and(|mut d| d.next().is_none()) {
            let _ = std::fs::remove_dir(&path);
        }
    }
    Ok(())
}

/// Install a tap formula: pour its bottle when it has one for this host,
/// else download its source and run its `def install`; then write the
/// receipt, link it and run its `post_install`.
pub fn install_formula(
    config: &Config,
    formula: &TapFormula,
    on_request: bool,
    quiet: bool,
) -> Result<Keg> {
    let paths = &config.paths;
    let version = formula
        .def
        .version()
        .map(str::to_owned)
        .or_else(|| {
            formula
                .record
                .get("stable_version")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .ok_or_else(|| {
            anyhow!(
                "{} has no version. Add `version \"x.y\"` to the formula",
                formula.name
            )
        })?;
    let revision = formula
        .record
        .get("revision")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let pkg_version = if revision > 0 {
        format!("{version}_{revision}")
    } else {
        version.clone()
    };
    let bottle = formula
        .record
        .get("bottle_checksum")
        .and_then(Value::as_str);
    let work = tempfile::Builder::new()
        .prefix(&format!("ferment-{}-", formula.name))
        .tempdir_in(&config.paths.temp)
        .with_context(|| {
            format!(
                "create a build directory in {}",
                config.paths.temp.display()
            )
        })?;
    let _lock = crate::install::package_lock(config, &formula.name, "formula")?;
    let keg = Keg::new(paths, &formula.name, &pkg_version);
    // A reinstall sets the old keg aside below, so from here Ctrl-C waits
    // until it is replaced or put back. A first install waits only from the
    // receipt on (below), so a download or build can still be stopped.
    let _deferred_reinstall = keg.path.exists().then(crate::interrupt::defer);
    // A reinstall: unlink the keg first, as brew does, and keep it aside
    // until the new one is built, so a failed download or build restores it.
    let was_linked =
        cellar::linked_version(paths, &formula.name).as_deref() == Some(pkg_version.as_str());
    // Next to the Cellar, so the rename never crosses file systems.
    let aside = crate::install::staging_root(paths).join(format!(
        "ferment-old-{}-{}-{pkg_version}",
        std::process::id(),
        formula.name
    ));
    let replaced = keg.path.exists();
    if replaced {
        let _ = std::fs::create_dir_all(aside.parent().unwrap_or(&aside));
        if was_linked {
            link::unlink(paths, &keg, false)?;
        }
        if let Err(error) = std::fs::rename(&keg.path, &aside) {
            if was_linked {
                let _ = link::link(paths, &keg, LinkOptions::default());
            }
            return Err(error)
                .with_context(|| format!("move the old keg {} aside", keg.path.display()));
        }
    }
    let context = ferment_rb::InstallContext {
        name: formula.name.clone(),
        version: version.clone(),
        keg: keg.path.clone(),
        homebrew_prefix: paths.prefix.clone(),
        cellar: paths.cellar.clone(),
        build_dir: work.path().to_path_buf(),
        env: crate::build::env::tap_environment(),
        verbose: false,
        prebuilt_only: true,
        clean_env: true,
        resources: Vec::new(),
    };
    let full_name = format!("{}/{}", formula.tap.full(), formula.name);
    let built = match bottle {
        // A failed pour (download, checksum, unpack) is that error, not a
        // missing feature; running `fm install` again retries the download.
        Some(sha256) => pour_bottle(config, formula, &pkg_version, sha256, &keg, quiet)
            .map(Some)
            .with_context(|| {
                format!("pour the bottle of {full_name}. Check the network and run the install again to retry")
            }),
        None => {
            if !quiet {
                ui::ohai(&format!("Installing {full_name}"));
            }
            build_with_ruby_subset(config, formula, &version, &context).map(|()| None)
        }
    };
    let _deferred = crate::interrupt::defer();
    // The keg counts as installed once its receipt is written; until then
    // any error restores the old keg, which is removed only after that.
    let finished = built.and_then(|changed_files| -> Result<bool> {
        let poured = changed_files.is_some();
        std::fs::create_dir_all(keg.path.join(".brew"))?;
        std::fs::copy(
            &formula.file,
            keg.path.join(".brew").join(format!("{}.rb", formula.name)),
        )?;
        // Same entry shape as core receipts, so brew's dependents checks read them.
        let index = crate::store::open_index(config).ok();
        let runtime_dependencies: Vec<Value> =
            runtime_dependency_names(&formula.record, &config.platform)
                .into_iter()
                .map(|dep| {
                    let found = index
                        .as_ref()
                        .and_then(|index| index.formula_id(&dep).map(|id| (index, id)));
                    let Some((index, id)) = found else {
                        return json!({"full_name": dep, "declared_directly": true});
                    };
                    json!({
                        "full_name": dep,
                        "version": index.formula_version(id),
                        "revision": index.formula_revision(id),
                        "bottle_rebuild": index.formula_rebuild(id),
                        "pkg_version": index.formula_pkg_version(id),
                        "declared_directly": true,
                    })
                })
                .collect();
        let receipt = json!({
            "homebrew_version": format!("ferment {}", env!("CARGO_PKG_VERSION")),
            "used_options": [],
            "unused_options": [],
            "built_as_bottle": poured,
            "poured_from_bottle": poured,
            "loaded_from_api": false,
            "loaded_from_internal_api": false,
            "installed_on_request": on_request,
            "changed_files": changed_files.unwrap_or_default(),
            "time": std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs()),
            "source_modified_time": 0,
            "compiler": "clang",
            "aliases": [],
            "runtime_dependencies": runtime_dependencies,
            "source": {
                "spec": "stable",
                "versions": {"stable": version, "head": null, "version_scheme": 0, "compatibility_version": null},
                "path": formula.file.to_string_lossy(),
                "tap_git_head": null,
                "tap": formula.tap.full(),
            },
            "arch": config.platform.arch_name(),
            "built_on": {"os": if config.platform.is_macos() { "Macintosh" } else { "Linux" }},
        });
        crate::receipt::write(&keg.path, &receipt)?;
        Ok(poured)
    });
    let poured = match finished {
        Ok(poured) => poured,
        Err(error) => {
            let _ = crate::install::make_writable_and_remove(&keg.path);
            if replaced && std::fs::rename(&aside, &keg.path).is_ok() && was_linked {
                let _ = link::link(paths, &keg, LinkOptions::default());
            }
            let _ = std::fs::remove_dir(paths.cellar.join(&formula.name));
            return Err(error);
        }
    };
    if replaced {
        let _ = crate::install::make_writable_and_remove(&aside);
    }
    if poured {
        crate::install::install_etc_var(config, &keg)?;
    }
    let record = serde_json::from_value::<crate::api::FormulaRecord>(formula.record.clone()).ok();
    if let Some(record) = &record
        && (record.service_run_args.is_some()
            || record.service_run_kwargs.is_some()
            || record.service_name_args.is_some())
    {
        crate::services::write_keg_service_files(config, &keg.path, &formula.name, record)?;
    }
    // Replace any older linked version.
    if let Some(old) =
        cellar::linked_version(paths, &formula.name).filter(|old| *old != pkg_version)
    {
        link::unlink(paths, &Keg::new(paths, &formula.name, &old), false)?;
    }
    link::optlink(paths, &keg, &[])?;
    // brew's rule, as for core formulae: macOS reasons do not apply on Linux.
    let keg_only = record.as_ref().map_or_else(
        || formula.record.get("keg_only_args").is_some(),
        |record| record.is_keg_only_on(&config.platform),
    );
    if !keg_only && let Err(error) = link::link(paths, &keg, LinkOptions::default()) {
        ui::error(&format!(
            "The `fm link` step did not complete successfully\nThe formula built, but is not symlinked into {}\n{error:#}",
            paths.prefix.display()
        ));
    }
    let context = ferment_rb::InstallContext {
        build_dir: keg.path.clone(),
        prebuilt_only: false,
        ..context
    };
    if let Some(record) = record.filter(|record| !record.post_install_steps.is_empty())
        && let Err(error) = crate::post_install::run(config, &keg, &record)
    {
        ui::warn(&format!(
            "The post-install step did not complete successfully\n{error:#}\nYou can try again using:\n  fm postinstall {full_name}"
        ));
    }
    if formula.def.has_post_install()
        && let Err(error) = formula.def.run_post_install(&context)
    {
        ui::warn(&format!(
            "The post-install step did not complete successfully\n{error}\nYou can try again using:\n  fm postinstall {full_name}"
        ));
    }
    if !quiet {
        let badge = if ui::emoji() { "🍺  " } else { "" };
        crate::ui::say(format_args!(
            "{badge}{}: {}",
            keg.path.display(),
            cellar::abv(&keg.path)
        ));
        if let Ok(Some(caveats)) = formula.def.caveats(&context) {
            ui::ohai("Caveats");
            crate::ui::say(format_args!("{}", caveats.trim_end()));
        }
    }
    Ok(keg)
}

/// The `racks` that came from a tap (receipt `source.tap` is not
/// `homebrew/core`), as `(full name, installed version, tap version)` for
/// those whose tap file now has a newer version.
pub fn outdated_formulae<'a>(
    config: &Config,
    racks: impl IntoIterator<Item = &'a Rack>,
) -> Vec<(String, String, String)> {
    let paths = &config.paths;
    let host = host(config);
    let mut outdated = Vec::new();
    for rack in racks {
        let (name, keg) = (&rack.name, rack.current());
        let Some(tap_name) = rack.tap().and_then(TapName::parse) else {
            continue;
        };
        let Some(file) = find_formula_file(paths, &tap_name, name) else {
            continue;
        };
        let Ok(source) = std::fs::read_to_string(&file) else {
            continue;
        };
        let Ok(def) =
            ferment_rb::load_formula_file(&source, &file, &tap_name.path(paths), name, &host)
        else {
            continue;
        };
        let Some(latest) = def.version().map(str::to_owned) else {
            continue;
        };
        if crate::version::compare_pkg_versions(&keg.version, &latest) == std::cmp::Ordering::Less {
            outdated.push((
                format!("{}/{name}", tap_name.full()),
                keg.version.clone(),
                latest,
            ));
        }
    }
    outdated
}

/// The `user/repo/name` an installed tap formula came from.
pub fn installed_full_name(paths: &Paths, name: &str) -> Option<String> {
    let receipt = cellar::current_keg(paths, name)?.receipt()?;
    let tap = receipt.tap().filter(|tap| *tap != "homebrew/core")?;
    Some(format!("{tap}/{name}"))
}

/// `git pull --ff-only` every installed tap in parallel. Returns the taps
/// that changed and the errors of those that failed.
pub fn update_all(paths: &Paths) -> (Vec<String>, Vec<String>) {
    let taps = installed_taps(paths);
    let results: Vec<(String, Result<bool>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = taps
            .iter()
            .map(|tap| {
                let dir = tap.path(paths);
                scope.spawn(move || (tap.full(), crate::git::pull_ff_only(&dir)))
            })
            .collect();
        handles
            .into_iter()
            .filter_map(|handle| handle.join().ok())
            .collect()
    });
    let mut changed = Vec::new();
    let mut errors = Vec::new();
    for (name, outcome) in results {
        match outcome {
            Ok(true) => changed.push(name),
            Ok(false) => {}
            Err(error) => errors.push(format!("{name}: {error:#}")),
        }
    }
    (changed, errors)
}

/// Load `user/repo/token` from its tap (tapping it first) and return the
/// token and the cask in Homebrew's API JSON shape.
/// Load `user/repo/token` and return its token and API-shaped record.
pub fn load_cask_json(config: &Config, full_name: &str, quiet: bool) -> Result<(String, Vec<u8>)> {
    let (tap_name, token) = split_full_name(full_name)
        .ok_or_else(|| anyhow!("{full_name} is not a tap cask name. Use user/repo/token"))?;
    tap(&config.paths, &tap_name, None, quiet)?;
    let file = find_cask_file(&config.paths, &tap_name, &token).ok_or_else(|| {
        anyhow!(
            "Cask '{full_name}' is unavailable: the tap {} has no Casks/{token}.rb",
            tap_name.full()
        )
    })?;
    local_cask_json(config, &tap_name, &token, &file).map(|json| (token, json))
}

/// Read a cask from a local checkout without tapping or updating it.
pub(crate) fn local_cask_json(
    config: &Config,
    tap_name: &TapName,
    token: &str,
    file: &Path,
) -> Result<Vec<u8>> {
    let full_name = format!("{}/{token}", tap_name.full());
    crate::trust::require(&config.paths, crate::trust::Kind::Cask, tap_name, token)?;
    let source =
        std::fs::read_to_string(file).with_context(|| format!("read {}", file.display()))?;
    let not_yet = |reason: String| {
        anyhow::Error::new(NotYetSupported {
            full_name: full_name.clone(),
            reason,
        })
    };
    let def = ferment_rb::load_cask(&source, token, &host(config)).map_err(|error| {
        if matches!(
            error.kind,
            ferment_rb::ErrorKind::Unsupported | ferment_rb::ErrorKind::Syntax
        ) {
            not_yet(format!("{} {error}", file.display()))
        } else {
            anyhow!("{full_name} ({}): {error}", file.display())
        }
    })?;
    let mut record = def.to_api_record();
    if let Some(object) = record.as_object_mut() {
        object
            .entry("tap_string")
            .or_insert_with(|| Value::String(tap_name.full()));
    }
    Ok(serde_json::to_vec(&record)?)
}

/// The Ruby file of the tap cask `user/repo/token` (for its flight blocks).
pub fn cask_ruby_source(config: &Config, full_name: &str) -> Result<String> {
    let (tap_name, token) = split_full_name(full_name)
        .ok_or_else(|| anyhow!("{full_name} is not a tap cask name. Use user/repo/token"))?;
    let file = find_cask_file(&config.paths, &tap_name, &token)
        .ok_or_else(|| anyhow!("The tap {} has no Casks/{token}.rb", tap_name.full()))?;
    std::fs::read_to_string(&file).with_context(|| format!("read {}", file.display()))
}

#[cfg(test)]
mod tests {
    #[test]
    fn uses_from_macos_dependencies_count_on_linux() {
        let record = serde_json::json!({
            "stable_dependencies": ["apr", {"bison": [":build"]}],
            "stable_uses_from_macos": [["libxml2"], [{"cyrus-sasl": ":build"}], [{"zlib": null, ":since": ":sonoma"}]],
        });
        let linux = crate::config::Platform {
            os: crate::config::Os::Linux,
            arch: crate::config::Arch::Arm64,
            macos_version: None,
        };
        assert_eq!(
            runtime_dependency_names(&record, &linux),
            ["apr", "libxml2", "zlib"]
        );
        assert_eq!(
            build_dependency_names(&record, &linux),
            ["bison", "cyrus-sasl"]
        );
        let sonoma = crate::config::Platform {
            os: crate::config::Os::Macos,
            arch: crate::config::Arch::Arm64,
            macos_version: Some((14, 0)),
        };
        assert_eq!(runtime_dependency_names(&record, &sonoma), ["apr"]);
    }

    use super::*;

    #[test]
    fn cleaner_sets_modes_by_content_and_prunes() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let keg = dir.path();
        let write = |rel: &str, data: &[u8]| {
            let path = keg.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, data).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        };
        // Thin 64-bit Mach-O headers: filetype 2 is MH_EXECUTE, 6 is MH_DYLIB.
        let macho = |filetype: u32| {
            let mut data = 0xfeed_facf_u32.to_le_bytes().to_vec();
            data.extend([0u8; 8]);
            data.extend(filetype.to_le_bytes());
            data
        };
        write("bin/tool", &macho(2));
        write("bin/script", b"#!/bin/sh\necho hi\n");
        write("lib/libx.dylib", &macho(6));
        write("lib/libx.la", b"libtool");
        write("lib/keep.la", b"libtool");
        write("share/doc/readme", b"text");
        std::fs::create_dir_all(keg.join("share/empty/deeper")).unwrap();
        std::os::unix::fs::symlink("missing", keg.join("bin/broken")).unwrap();
        clean_keg(keg, "demo", &["lib/keep.la".into()], false).unwrap();
        let mode = |rel: &str| {
            std::fs::metadata(keg.join(rel))
                .unwrap()
                .permissions()
                .mode()
                & 0o777
        };
        assert_eq!(mode("bin/tool"), 0o555);
        assert_eq!(mode("bin/script"), 0o555);
        assert_eq!(mode("lib/libx.dylib"), 0o444);
        assert!(!keg.join("lib/libx.la").exists());
        assert!(keg.join("lib/keep.la").exists());
        assert_eq!(
            mode("share/doc/readme"),
            0o644,
            "only bin, sbin and lib change modes"
        );
        assert!(!keg.join("share/empty").exists());
        assert!(std::fs::symlink_metadata(keg.join("bin/broken")).is_err());

        // On Linux every ELF file (libraries too) is executable.
        write("lib/libelf.so", b"\x7fELF rest");
        clean_keg(keg, "demo", &[], true).unwrap();
        assert_eq!(mode("lib/libelf.so"), 0o555);
    }

    #[test]
    fn tap_names_follow_brew() {
        let tap = TapName::parse("RaceToZero/homebrew-Tap").unwrap();
        assert_eq!(tap.full(), "racetozero/tap");
        for bad in ["../x", "a/..", "a/b c", "a/", "/b"] {
            assert!(TapName::parse(bad).is_none(), "{bad}");
        }
        assert_eq!(tap.remote(), "https://github.com/racetozero/homebrew-tap");
        let (tap, name) = split_full_name("hashicorp/tap/vault").unwrap();
        assert_eq!(
            (tap.full().as_str(), name.as_str()),
            ("hashicorp/tap", "vault")
        );
        assert!(split_full_name("wget").is_none());
    }

    /// The leniency GNU `patch -f -p1` has and brew's patches rely on:
    /// `git format-patch` mail around the diff, hunks that moved, fuzz in
    /// the outer context lines, new and deleted files, and `-p` levels.
    #[test]
    fn native_patch_applies_like_gnu_patch() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let lines: String = (1..=40).map(|n| format!("line {n}\n")).collect();
        // The file has 5 extra lines at the top (offset) and line 18
        // differs from the patch's leading context (fuzz 1).
        let shifted = format!(
            "{}{}",
            (1..=5).map(|n| format!("extra {n}\n")).collect::<String>(),
            lines.replace("line 18\n", "line 18 changed\n")
        );
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/main.c"), &shifted).unwrap();
        std::fs::write(dir.join("old.txt"), "gone\n").unwrap();
        let patch = r#"From 1234567890abcdef Mon Sep 17 00:00:00 2001
From: Someone <someone@example.com>
Subject: [PATCH] Fix the build

---
 src/main.c | 2 +-
 1 file changed, 1 insertion(+), 1 deletion(-)

diff --git a/src/main.c b/src/main.c
index 1111111..2222222 100644
--- a/src/main.c
+++ b/src/main.c
@@ -18,7 +18,7 @@
 line 18
 line 19
 line 20
-line 21
+line 21 fixed
 line 22
 line 23
 line 24
diff --git a/new/added.txt b/new/added.txt
new file mode 100644
--- /dev/null
+++ b/new/added.txt
@@ -0,0 +1,2 @@
+hello
+world
diff --git a/old.txt b/old.txt
deleted file mode 100644
--- a/old.txt
+++ /dev/null
@@ -1 +0,0 @@
-gone
-- 
2.43.0
"#;
        apply_patch(dir, patch.as_bytes(), 1).unwrap();
        let patched = std::fs::read_to_string(dir.join("src/main.c")).unwrap();
        assert_eq!(patched, shifted.replace("line 21\n", "line 21 fixed\n"));
        assert_eq!(
            std::fs::read_to_string(dir.join("new/added.txt")).unwrap(),
            "hello\nworld\n"
        );
        assert!(!dir.join("old.txt").exists());

        // A git rename: its `rename from` names have no `a/` prefix, and the
        // directory it empties is removed.
        std::fs::create_dir_all(dir.join("gems/x-1.0")).unwrap();
        std::fs::write(dir.join("gems/x-1.0/x.rb"), "x\n").unwrap();
        let rename = "diff --git a/gems/x-1.0/x.rb b/gems/x-1.1/x.rb\nsimilarity index 100%\nrename from gems/x-1.0/x.rb\nrename to gems/x-1.1/x.rb\n";
        apply_patch(dir, rename.as_bytes(), 1).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("gems/x-1.1/x.rb")).unwrap(),
            "x\n"
        );
        assert!(!dir.join("gems/x-1.0").exists());

        // `-p0` with plain `diff -u` names, and `-p2` for a nested tree.
        std::fs::write(dir.join("a.txt"), "one\ntwo\n").unwrap();
        let plain = "--- a.txt.orig\t2024-01-01 00:00:00\n+++ a.txt\t2024-01-01 00:00:00\n@@ -1,2 +1,2 @@\n one\n-two\n+TWO\n";
        apply_patch(dir, plain.as_bytes(), 0).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "one\nTWO\n"
        );
        let nested = "--- x/y/a.txt\n+++ x/y/a.txt\n@@ -1,2 +1,2 @@\n-one\n+ONE\n TWO\n";
        apply_patch(dir, nested.as_bytes(), 2).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "ONE\nTWO\n"
        );

        // A blank context line whose space an editor stripped still applies.
        std::fs::write(dir.join("b.txt"), "x\n\ny\n").unwrap();
        let eaten = "--- a/b.txt\n+++ b/b.txt\n@@ -1,3 +1,3 @@\n x\n\n-y\n+Y\n";
        apply_patch(dir, eaten.as_bytes(), 1).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("b.txt")).unwrap(),
            "x\n\nY\n"
        );

        // A hunk cut short of its header's counts applies the lines it has.
        let short = "--- a/b.txt\n+++ b/b.txt\n@@ -1,5 +1,5 @@\n x\n \n-Y\n+y\n";
        apply_patch(dir, short.as_bytes(), 1).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("b.txt")).unwrap(),
            "x\n\ny\n"
        );

        // A hunk whose changed lines are not in the file fails the patch.
        let wrong = "--- a/a.txt\n+++ b/a.txt\n@@ -1,2 +1,2 @@\n-three\n+3\n TWO\n";
        let error = apply_patch(dir, wrong.as_bytes(), 1).unwrap_err();
        assert!(format!("{error:#}").contains("do not apply"), "{error:#}");
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "ONE\nTWO\n"
        );
        // Paths that leave the source tree are refused.
        let escape = "--- a/../evil\n+++ b/../evil\n@@ -0,0 +1 @@\n+x\n";
        assert!(apply_patch(dir, escape.as_bytes(), 1).is_err());
        assert!(!tmp.path().parent().unwrap().join("evil").exists());
    }
}
