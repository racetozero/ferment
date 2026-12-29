//! `list` / `ls`: installed formulae and casks, their versions, or the files
//! of one keg. Reads only the Cellar, the Caskroom and the link
//! directories; the package index is opened only to resolve an alias that
//! has no rack of its own.

use super::Ctx;
use crate::args::Args;
use anyhow::{Context as _, Result, bail};
use ferment_core::cellar;
use ferment_core::config::Paths;
use ferment_core::query::installed::{self, InstalledCask, Rack};
use ferment_core::query::term;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;

/// brew's `TAP_AND_NAME_COMPARISON`: plain names first, then `user/repo/name`.
fn tap_and_name(a: &String, b: &String) -> std::cmp::Ordering {
    (a.contains('/'), a).cmp(&(b.contains('/'), b))
}

/// Names of directories (and other entries, as `ls` shows them) in `dir`,
/// without hidden ones, sorted bytewise.
fn entries(dir: &Path) -> Vec<String> {
    let Ok(read) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = read
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .collect();
    names.sort_unstable();
    names
}

/// The basename of a symlink's resolved target, when it resolves to a directory.
fn link_target_name(path: &Path) -> Option<String> {
    if !path.is_symlink() || !path.is_dir() {
        return None;
    }
    let real = std::fs::canonicalize(path).ok()?;
    real.file_name()
        .map(|name| name.to_string_lossy().into_owned())
}

fn json_string_or_null(value: Option<&str>) -> String {
    value.map_or_else(
        || "null".to_owned(),
        |text| serde_json::Value::from(text).to_string(),
    )
}

/// `list --versions --json`, the single-line JSON of brew's Bash fast path.
fn versions_json(paths: &Paths, formulae: bool, casks: bool) -> String {
    let mut formula_items = Vec::new();
    if formulae {
        for name in entries(&paths.cellar) {
            let rack = paths.cellar.join(&name);
            if !rack.is_dir() || rack.is_symlink() {
                continue;
            }
            let mut versions: Vec<String> = entries(&rack)
                .into_iter()
                .filter(|version| rack.join(version).is_dir())
                .collect();
            if versions.is_empty() {
                continue;
            }
            versions.sort();
            versions.dedup();
            let linked = link_target_name(&paths.linked().join(&name));
            let opt = link_target_name(&paths.opt().join(&name));
            let pinned = link_target_name(&paths.pinned().join(&name));
            formula_items.push(format!(
                "{{\"name\":{},\"versions\":{},\"linked_version\":{},\"optlinked_version\":{},\"pinned_version\":{}}}",
                serde_json::Value::from(name.as_str()),
                serde_json::to_string(&versions).unwrap_or_default(),
                json_string_or_null(linked.as_deref()),
                json_string_or_null(opt.as_deref()),
                json_string_or_null(pinned.as_deref()),
            ));
        }
    }
    let mut cask_items: Vec<(String, String)> = Vec::new();
    if casks {
        let mut tokens: Vec<(String, Vec<String>)> = Vec::new();
        for entry in entries(&paths.caskroom) {
            let path = paths.caskroom.join(&entry);
            if !path.is_dir() {
                continue;
            }
            let token = if path.is_symlink() {
                link_target_name(&path).unwrap_or(entry)
            } else {
                entry
            };
            let metadata = paths.caskroom.join(&token).join(".metadata");
            let mut versions = Vec::new();
            for version in entries(&metadata) {
                let stamps = entries(&metadata.join(&version));
                let installed = stamps.iter().any(|stamp| {
                    let casks_dir = metadata.join(&version).join(stamp).join("Casks");
                    std::fs::read_dir(casks_dir).is_ok_and(|mut files| {
                        files.any(|file| {
                            file.is_ok_and(|file| {
                                let name = file.file_name();
                                let name = name.to_string_lossy();
                                name.ends_with(".rb") || name.ends_with(".json")
                            })
                        })
                    })
                });
                if installed {
                    versions.push(version);
                }
            }
            if versions.is_empty() {
                continue;
            }
            match tokens.iter_mut().find(|(known, _)| *known == token) {
                Some((_, known)) => known.extend(versions),
                None => tokens.push((token, versions)),
            }
        }
        tokens.sort();
        for (token, mut versions) in tokens {
            versions.sort();
            versions.dedup();
            let pinned =
                link_target_name(&paths.prefix.join("var/homebrew/pinned_casks").join(&token));
            cask_items.push((
                token.clone(),
                format!(
                    "{{\"token\":{},\"versions\":{},\"pinned_version\":{}}}",
                    serde_json::Value::from(token.as_str()),
                    serde_json::to_string(&versions).unwrap_or_default(),
                    json_string_or_null(pinned.as_deref()),
                ),
            ));
        }
    }
    let casks: Vec<String> = cask_items.into_iter().map(|(_, item)| item).collect();
    format!(
        "{{\"formulae\":[{}],\"casks\":[{}]}}",
        formula_items.join(","),
        casks.join(",")
    )
}

/// Run `ls` like brew does for the no-name forms with `-l`, `-r`, `-t` or a
/// terminal (`-Cq` with `COLUMNS`).
fn run_ls(dir: &Path, ls_args: &[&str], out: &mut impl std::io::Write) -> Result<()> {
    let mut command = Command::new("ls");
    if term::stdout_is_tty() {
        command.arg("-Cq").env("COLUMNS", term::width().to_string());
    }
    command.args(ls_args).arg(dir).env_remove("CLICOLOR");
    let output = command
        .output()
        .with_context(|| format!("run `ls` on {}", dir.display()))?;
    out.write_all(&output.stdout)?;
    if !output.status.success() {
        bail!(
            "`ls {}` failed: {}",
            dir.display(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

/// The keg `list NAME` shows: the rack's current keg. An alias or rename
/// without a rack is resolved through the index.
fn keg_for(ctx: &mut Ctx, name: &str) -> Result<Option<PathBuf>> {
    let paths = ctx.config.paths.clone();
    let short = installed::short_name(name);
    if let Some(rack) = Rack::read(&paths, short) {
        return Ok(Some(rack.current().path.clone()));
    }
    if let Ok(index) = ctx.index()
        && let Some(id) = index.resolve_formula(name)
        && let Some(rack) = Rack::read(&paths, index.formula_name(id))
    {
        return Ok(Some(rack.current().path.clone()));
    }
    Ok(None)
}

/// brew's `Metafiles.list?`: README, LICENSE, NEWS and similar files.
fn is_metafile(file: &str) -> bool {
    if file == ".DS_Store" || file == "INSTALL_RECEIPT.json" {
        return false;
    }
    let lower = file.to_lowercase();
    let first = lower.split(['.', '-']).next().unwrap_or("");
    if ["copying", "copyright", "license", "licence"].contains(&first) {
        return false;
    }
    let extensions = [
        ".adoc",
        ".asc",
        ".asciidoc",
        ".creole",
        ".html",
        ".markdown",
        ".md",
        ".mdown",
        ".mediawiki",
        ".mkdn",
        ".org",
        ".pod",
        ".rdoc",
        ".rst",
        ".rtf",
        ".textile",
        ".txt",
        ".wiki",
    ];
    let stem = match lower.rfind('.') {
        Some(dot) if dot > 0 && extensions.contains(&&lower[dot..]) => &lower[..dot],
        _ => lower.as_str(),
    };
    ![
        "about",
        "authors",
        "changelog",
        "changes",
        "history",
        "news",
        "notes",
        "notice",
        "readme",
        "todo",
    ]
    .contains(&stem)
}

fn sorted_children(dir: &Path) -> Vec<PathBuf> {
    let mut children: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|read| read.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    children.sort();
    children
}

fn files_under(dir: &Path, out: &mut Vec<PathBuf>) {
    for child in sorted_children(dir) {
        if child.is_dir() && !child.is_symlink() {
            files_under(&child, out);
        } else {
            out.push(child);
        }
    }
}

fn print_remaining(
    files: &[PathBuf],
    root: &Path,
    other: &str,
    out: &mut impl std::io::Write,
) -> Result<()> {
    match files {
        [] => {}
        [only] => writeln!(out, "{}", only.display())?,
        _ => writeln!(out, "{}/ ({} {other}files)", root.display(), files.len())?,
    }
    Ok(())
}

fn print_dir(root: &Path, lib: bool, out: &mut impl std::io::Write) -> Result<()> {
    let mut dirs = Vec::new();
    let mut remaining = Vec::new();
    let mut other = "";
    for child in sorted_children(root) {
        let name = child
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let ext = child
            .extension()
            .map(|ext| ext.to_string_lossy().into_owned())
            .unwrap_or_default();
        if child.is_dir() {
            dirs.push(child);
        } else if lib && ["cps", "dylib", "pc"].contains(&ext.as_str()) && !child.is_symlink() {
            writeln!(out, "{}", child.display())?;
            other = "other ";
        } else if name != ".DS_Store" {
            remaining.push(child);
        }
    }
    for dir in dirs {
        let mut files = Vec::new();
        files_under(&dir, &mut files);
        print_remaining(&files, &dir, "", out)?;
    }
    print_remaining(&remaining, root, other, out)
}

/// brew's `PrettyListing` for `list NAME` on a terminal.
fn pretty_listing(keg: &Path, out: &mut impl std::io::Write) -> Result<()> {
    let mut children = sorted_children(keg);
    children.sort_by_key(|path| path.to_string_lossy().to_lowercase());
    for child in children {
        let name = child
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        match name.as_str() {
            "bin" | "sbin" => {
                let mut files = Vec::new();
                files_under(&child, &mut files);
                for file in files {
                    writeln!(out, "{}", file.display())?;
                }
            }
            "lib" => print_dir(&child, true, out)?,
            ".brew" => {}
            _ if child.is_dir() => {
                if child.is_symlink() {
                    let target = std::fs::read_link(&child).unwrap_or_default();
                    writeln!(out, "{} -> {}", child.display(), target.display())?;
                } else {
                    print_dir(&child, false, out)?;
                }
            }
            _ if is_metafile(&name) => writeln!(out, "{}", child.display())?,
            _ => {}
        }
    }
    Ok(())
}

fn find_files(roots: &[PathBuf], out: &mut impl std::io::Write) -> Result<()> {
    let output = Command::new("find")
        .args(roots)
        .args(["-not", "-type", "d", "-not", "-name", ".DS_Store", "-print"])
        .output()
        .context("run `find` to list the installed files")?;
    out.write_all(&output.stdout)?;
    Ok(())
}

pub fn list(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let formula_flag = args.flag(&["--formula", "--formulae"]);
    let cask_flag = args.flag(&["--cask", "--casks"]);
    let versions = args.flag(&["--versions"]);
    let json = args.flag(&["--json"]);
    let multiple = args.flag(&["--multiple"]);
    let pinned = args.flag(&["--pinned"]);
    let full_name = args.flag(&["--full-name"]);
    let one = args.flag(&["-1"]);
    let long = args.flag(&["-l"]);
    let reverse = args.flag(&["-r"]);
    let by_time = args.flag(&["-t"]);
    let on_request = args.flag(&["--installed-on-request"]);
    let as_dependency = args.flag(&["--no-installed-on-request"]);
    let from_bottle = args.flag(&["--poured-from-bottle"]);
    let from_source = args.flag(&["--built-from-source"]);
    let named = args.named()?;
    if formula_flag && cask_flag {
        bail!("Options --formula and --cask are mutually exclusive. Pass only one of them");
    }
    let paths = ctx.config.paths.clone();
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());

    if json {
        if !versions {
            bail!("`fm list --json` requires `--versions`. Run `fm list --versions --json`");
        }
        if !named.is_empty() {
            bail!(
                "`fm list --versions --json` does not take names; it always lists every installed package. Remove the names"
            );
        }
        if one || long || reverse || by_time {
            bail!(
                "`fm list --versions --json` cannot be combined with `-1`, `-l`, `-r` or `-t`. Remove those flags"
            );
        }
        writeln!(out, "{}", versions_json(&paths, !cask_flag, !formula_flag))?;
        return Ok(0);
    }

    let filters: Vec<&str> = [
        (on_request, "`--installed-on-request`"),
        (as_dependency, "`--no-installed-on-request`"),
        (from_bottle, "`--poured-from-bottle`"),
        (from_source, "`--built-from-source`"),
    ]
    .iter()
    .filter(|(on, _)| *on)
    .map(|(_, name)| *name)
    .collect();
    let include_casks = cask_flag || (!formula_flag && named.is_empty());

    if full_name && filters.is_empty() {
        let mut formula_names: Vec<String> = if cask_flag {
            Vec::new()
        } else if named.is_empty() {
            installed::racks(&paths)
                .iter()
                .map(Rack::full_name)
                .collect()
        } else {
            let mut names = Vec::new();
            for name in &named {
                match Rack::read(&paths, installed::short_name(name)) {
                    Some(rack) => names.push(rack.full_name()),
                    None => bail!(
                        "No such keg: {}",
                        paths.cellar.join(installed::short_name(name)).display()
                    ),
                }
            }
            names
        };
        formula_names.sort_by(tap_and_name);
        let print = |names: &[String], out: &mut dyn std::io::Write| -> Result<()> {
            if names.is_empty() {
                return Ok(());
            }
            if one {
                for name in names {
                    writeln!(out, "{name}")?;
                }
            } else {
                write!(out, "{}", term::columns(names))?;
            }
            Ok(())
        };
        print(&formula_names, &mut out)?;
        if include_casks {
            let mut cask_names: Vec<String> = installed::casks(&paths)
                .iter()
                .map(|cask| {
                    let tap = cask.receipt(&paths).and_then(|receipt| {
                        receipt
                            .pointer("/source/tap")
                            .and_then(|tap| tap.as_str())
                            .map(str::to_owned)
                    });
                    match tap {
                        Some(tap) if tap != "homebrew/cask" => format!("{tap}/{}", cask.token),
                        _ => cask.token.clone(),
                    }
                })
                .collect();
            cask_names.sort_by(tap_and_name);
            print(&cask_names, &mut out)?;
        }
        out.flush()?;
        return Ok(0);
    }

    if pinned {
        let pinned_casks = paths.prefix.join("var/homebrew/pinned_casks");
        let formula_entry = |name: &str| -> Option<String> {
            let link = paths.pinned().join(name);
            let target = std::fs::read_link(&link).ok()?;
            Some(if versions {
                format!(
                    "{name} {}",
                    target
                        .file_name()
                        .map(|v| v.to_string_lossy().into_owned())
                        .unwrap_or_default()
                )
            } else {
                name.to_owned()
            })
        };
        let cask_entry = |token: &str| -> Option<String> {
            let link = pinned_casks.join(token);
            if !link.is_symlink() || !link.exists() {
                return None;
            }
            Some(if versions {
                format!("{token} {}", link_target_name(&link).unwrap_or_default())
            } else {
                token.to_owned()
            })
        };
        let mut entries_found: Vec<String> = Vec::new();
        let mut failed = false;
        if named.is_empty() {
            if !cask_flag {
                entries_found.extend(
                    installed::racks(&paths)
                        .iter()
                        .filter_map(|rack| formula_entry(&rack.name)),
                );
            }
            if !formula_flag {
                entries_found.extend(
                    entries(&paths.caskroom)
                        .iter()
                        .filter_map(|token| cask_entry(token)),
                );
            }
        } else {
            for name in &named {
                let short = installed::short_name(name);
                let mut found = false;
                let mut entry = None;
                if !cask_flag && paths.cellar.join(short).exists() {
                    found = true;
                    entry = formula_entry(short);
                }
                if !formula_flag && paths.caskroom.join(short).exists() {
                    found = true;
                    entry = entry.or_else(|| cask_entry(short));
                }
                match (found, entry) {
                    (true, None) => ferment_core::ui::warn(&format!("{short} not pinned")),
                    (false, _) => failed = true,
                    (true, Some(entry)) => entries_found.push(entry),
                }
            }
        }
        entries_found.sort_by(tap_and_name);
        for entry in entries_found {
            writeln!(out, "{entry}")?;
        }
        out.flush()?;
        return Ok(u8::from(failed));
    }

    if versions || multiple {
        let mut failed = false;
        if !cask_flag {
            let mut racks: Vec<String> = if named.is_empty() {
                cellar::rack_names(&paths)
            } else {
                named
                    .iter()
                    .map(|name| installed::short_name(name).to_owned())
                    .filter(|name| {
                        let exists = paths.cellar.join(name).is_dir();
                        failed |= !exists;
                        exists
                    })
                    .collect()
            };
            racks.sort();
            let kegs = cellar::scan(&racks, |name| {
                // Directory order, hidden kegs included, as Ruby's `subdirs`.
                let mut empty = true;
                let kegs: Vec<String> = std::fs::read_dir(paths.cellar.join(name))
                    .into_iter()
                    .flatten()
                    .flatten()
                    .filter_map(|entry| {
                        let keg = entry.file_name().to_string_lossy().into_owned();
                        empty &= keg.starts_with('.');
                        let is_dir = entry.file_type().is_ok_and(|kind| {
                            kind.is_dir() || (kind.is_symlink() && entry.path().is_dir())
                        });
                        is_dir.then_some(keg)
                    })
                    .collect();
                // brew ignores an empty rack, unless it was asked for.
                (!empty || !named.is_empty()).then_some(kegs)
            });
            for (name, kegs) in racks.iter().zip(kegs) {
                let Some(kegs) = kegs.filter(|kegs| !multiple || kegs.len() > 1) else {
                    continue;
                };
                writeln!(out, "{name} {}", kegs.join(" "))?;
            }
        }
        if include_casks && !multiple {
            let casks: Vec<InstalledCask> = if named.is_empty() {
                installed::casks(&paths)
            } else {
                named
                    .iter()
                    .filter_map(|name| {
                        let found = InstalledCask::read(&paths, installed::short_name(name));
                        failed |= found.is_none();
                        found
                    })
                    .collect()
            };
            for cask in casks {
                writeln!(out, "{} {}", cask.token, cask.version)?;
            }
        }
        out.flush()?;
        return Ok(u8::from(failed));
    }

    if !filters.is_empty() {
        if !named.is_empty() {
            bail!(
                "Invalid usage: Cannot use {} with formula arguments. Remove the names",
                filters.join(", ")
            );
        }
        let mut racks = installed::racks(&paths);
        if by_time {
            let mtime = |rack: &Rack| {
                std::fs::metadata(paths.cellar.join(&rack.name))
                    .and_then(|meta| meta.modified())
                    .ok()
            };
            racks.sort_by_key(|rack| std::cmp::Reverse(mtime(rack)));
        } else if full_name {
            racks.sort_by(|a, b| tap_and_name(&a.full_name(), &b.full_name()));
        }
        if reverse {
            racks.reverse();
        }
        for rack in &racks {
            let receipt = rack.receipt();
            let on_request_tab = rack.on_request();
            let poured = receipt
                .and_then(|receipt| receipt.poured_from_bottle)
                .unwrap_or(false);
            let mut statuses = Vec::new();
            if on_request && on_request_tab {
                statuses.push("installed on request");
            }
            if as_dependency && !on_request_tab {
                statuses.push("installed as dependency");
            }
            if from_bottle && poured {
                statuses.push("poured from bottle");
            }
            if from_source && !poured {
                statuses.push("built from source");
            }
            if statuses.is_empty() {
                continue;
            }
            let name = if full_name {
                rack.full_name()
            } else {
                rack.name.clone()
            };
            if filters.len() > 1 {
                writeln!(out, "{name}: {}", statuses.join(", "))?;
            } else {
                writeln!(out, "{name}")?;
            }
        }
        out.flush()?;
        return Ok(0);
    }

    if named.is_empty() {
        let mut ls_args = Vec::new();
        if one {
            ls_args.push("-1");
        }
        if long {
            ls_args.push("-l");
        }
        if reverse {
            ls_args.push("-r");
        }
        if by_time {
            ls_args.push("-t");
        }
        let tty = term::stdout_is_tty();
        let headings = tty && !formula_flag && !cask_flag;
        let use_ls = tty || !ls_args.iter().all(|arg| *arg == "-1");
        if !cask_flag {
            let racks = entries(&paths.cellar);
            if !racks.is_empty() {
                if headings {
                    writeln!(out, "{}", term::ohai_title("Formulae"))?;
                }
                if use_ls {
                    out.flush()?;
                    run_ls(&paths.cellar, &ls_args, &mut out)?;
                } else {
                    for rack in racks {
                        writeln!(out, "{rack}")?;
                    }
                }
                if headings {
                    writeln!(out)?;
                }
            }
        }
        if !formula_flag {
            let tokens = entries(&paths.caskroom);
            if !tokens.is_empty() {
                if headings {
                    writeln!(out, "{}", term::ohai_title("Casks"))?;
                }
                if use_ls {
                    out.flush()?;
                    run_ls(&paths.caskroom, &ls_args, &mut out)?;
                } else {
                    for token in &tokens {
                        writeln!(out, "{token}")?;
                    }
                }
            }
            let mut broken: Vec<String> = tokens
                .iter()
                .filter(|token| {
                    let path = paths.caskroom.join(token);
                    path.is_symlink() && !path.exists()
                })
                .cloned()
                .collect();
            broken.sort();
            if !broken.is_empty() {
                out.flush()?;
                ferment_core::ui::warn(&format!(
                    "Broken Caskroom symlinks (`fm cleanup` removes them): {}",
                    broken.join(", ")
                ));
            }
        }
        out.flush()?;
        return Ok(0);
    }

    // Named: list the files of each keg or cask.
    let mut kegs = Vec::new();
    let mut casks = Vec::new();
    for name in &named {
        let short = installed::short_name(name);
        let keg = if cask_flag { None } else { keg_for(ctx, name)? };
        match keg {
            Some(keg) => kegs.push(keg),
            None if !formula_flag && paths.caskroom.join(short).exists() => {
                casks.push(short.to_owned())
            }
            None if cask_flag => bail!(
                "Cask '{short}' is not installed. Run `fm list --cask` to see the installed casks"
            ),
            None => bail!("No such keg: {}", paths.cellar.join(short).display()),
        }
    }
    if ctx.verbose || !term::stdout_is_tty() {
        out.flush()?;
        if !kegs.is_empty() {
            find_files(&kegs, &mut out)?;
        }
        for token in &casks {
            if InstalledCask::read(&paths, token).is_none() {
                bail!(
                    "Cask '{token}' is not installed. Run `fm list --cask` to see the installed casks"
                );
            }
        }
        if !casks.is_empty() {
            let roots: Vec<PathBuf> = casks
                .iter()
                .map(|token| paths.caskroom.join(token))
                .collect();
            find_files(&roots, &mut out)?;
        }
    } else {
        for keg in &kegs {
            pretty_listing(keg, &mut out)?;
        }
        for token in &casks {
            let Some(cask) = InstalledCask::read(&paths, token) else {
                bail!(
                    "Cask '{token}' is not installed. Run `fm list --cask` to see the installed casks"
                );
            };
            out.flush()?;
            find_files(&[cask.staged_path(&paths)], &mut out)?;
        }
    }
    out.flush()?;
    Ok(0)
}
