//! Path and environment commands: `--prefix`, `--cellar`, `--cache`,
//! `--caskroom`, `--repository`, `--taps`, `--env`, `--version`, `config`,
//! `shellenv`, `commands`, `formulae`, `casks`.

use super::Ctx;
use crate::args::Args;
use anyhow::{Result, bail};
use ferment_core::query::cache;
use ferment_core::query::names::{self, Only, Package};
use std::io::Write as _;

pub const USAGE: &str = "Example usage:
  fm search TEXT|/REGEX/
  fm info [FORMULA|CASK...]
  fm install FORMULA|CASK...
  fm update
  fm upgrade [FORMULA|CASK...]
  fm uninstall FORMULA|CASK...
  fm list [FORMULA|CASK...]

Interactive and agents:
  fm tui                   search, install and manage packages
  fm COMMAND --agent       one JSON line on stdout, never prompts
  fm skill                 the skill that teaches coding agents fm

Troubleshooting:
  fm config
  fm doctor
  fm install --verbose --debug FORMULA|CASK

Further help:
  fm commands
  fm help [COMMAND]
";

/// The Homebrew release whose behaviour ferment follows. `--version` prints
/// it first because scripts parse `Homebrew <version>` from the first line.
pub const HOMEBREW_COMPAT_VERSION: &str = "7.0.23";

/// Resolve a formula name for `--prefix`/`--cellar` without loading its
/// record: a core formula, alias or rename, a third-party tap file, or an
/// installed rack. Returns the rack name.
fn formula_rack_name(ctx: &mut Ctx, name: &str) -> Result<String> {
    let short = name.rsplit('/').next().unwrap_or(name).to_owned();
    let paths = ctx.config.paths.clone();
    if !name.contains('/') || name.starts_with("homebrew/core/") {
        let index = ctx.index()?;
        if let Some(id) = index.resolve_formula(name) {
            return Ok(index.formula_name(id).to_owned());
        }
    }
    let tap_file = names::tap_items(&paths, false).into_iter().any(|item| {
        item.name == short && (!name.contains('/') || item.full_name() == name.to_lowercase())
    });
    if tap_file || paths.cellar.join(&short).is_dir() {
        return Ok(short);
    }
    let index = ctx.index()?;
    bail!(names::no_formula_error(index, &paths, name))
}

pub fn prefix(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let installed = args.flag(&["--installed"]);
    let unbrewed = args.flag(&["--unbrewed"]);
    let named = args.named()?;
    if unbrewed {
        bail!(
            "`fm --prefix --unbrewed` is not implemented in this version of ferment yet. Update with `fm self-update`"
        );
    }
    if installed && named.is_empty() {
        bail!(
            "Invalid usage: `--installed` requires a formula argument. Run `fm --prefix --installed FORMULA`"
        );
    }
    let mut out = std::io::stdout().lock();
    if named.is_empty() {
        writeln!(out, "{}", ctx.config.paths.prefix.display())?;
        return Ok(0);
    }
    let mut missing = Vec::new();
    for name in &named {
        let rack = formula_rack_name(ctx, name)?;
        let opt = ctx.config.paths.opt().join(&rack);
        if installed && !opt.exists() {
            missing.push(rack);
            continue;
        }
        writeln!(out, "{}", opt.display())?;
    }
    if !missing.is_empty() {
        bail!(
            "The following formulae are not installed:\n{}",
            missing.join(" ")
        );
    }
    Ok(0)
}

pub fn cellar(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let named = args.named()?;
    let mut out = std::io::stdout().lock();
    if named.is_empty() {
        writeln!(out, "{}", ctx.config.paths.cellar.display())?;
    }
    for name in &named {
        let rack = formula_rack_name(ctx, name)?;
        writeln!(out, "{}", ctx.config.paths.cellar.join(rack).display())?;
    }
    Ok(0)
}

pub fn cache(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let tap_config = ctx.config.clone();
    let only = Only::from_flags(
        args.flag(&["--formula", "--formulae"]),
        args.flag(&["--cask", "--casks"]),
    )
    .map_err(anyhow::Error::msg)?;
    let source = args.flag(&["--build-from-source", "-s"]);
    let force_bottle = args.flag(&["--force-bottle"]);
    let bottle_tag = args.value("--bottle-tag");
    for unsupported in ["--os", "--arch"] {
        if args.value(unsupported).is_some() {
            bail!(
                "`fm --cache {unsupported}` is not supported yet. Run `fm --cache NAME` for this platform"
            );
        }
    }
    let named = args.named()?;
    let paths = ctx.config.paths.clone();
    if named.is_empty() {
        println!("{}", paths.cache.display());
        return Ok(0);
    }
    let platform_tag = bottle_tag.unwrap_or_else(|| ctx.config.platform.bottle_tag());
    let index = ctx.index()?;
    let mut out = std::io::stdout().lock();
    for name in &named {
        let package = names::resolve(index, &paths, name, only).map_err(anyhow::Error::msg)?;
        let path = match package {
            Package::Formula(id) => {
                let record = index.formula_record(id)?;
                let bottle = (!source || force_bottle)
                    .then(|| {
                        cache::bottle_path(&paths, index.formula_name(id), &record, &platform_tag)
                    })
                    .flatten();
                bottle.or_else(|| cache::source_path(&paths, &record))
            }
            Package::Cask(id) => cache::cask_path(
                &paths,
                &ferment_core::query::json::localized_cask(index, id)?,
            ),
            Package::Installed { full_name, .. } => {
                let formula = ferment_core::tap::load_formula(&tap_config, &full_name, true)?;
                ferment_core::tap::cache_path(&tap_config, &formula)
            }
        };
        match path {
            Some(path) => writeln!(out, "{}", path.display())?,
            None => bail!(
                "{name} has no download URL for this platform. Run `fm info {name}` to see what it supports"
            ),
        }
    }
    Ok(0)
}

pub fn caskroom(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let named = args.named()?;
    let mut out = std::io::stdout().lock();
    if named.is_empty() {
        writeln!(out, "{}", ctx.config.paths.caskroom.display())?;
    }
    for name in &named {
        let token = name.rsplit('/').next().unwrap_or(name);
        writeln!(out, "{}", ctx.config.paths.caskroom.join(token).display())?;
    }
    Ok(0)
}

pub fn repository(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let named = args.named()?;
    let mut out = std::io::stdout().lock();
    if named.is_empty() {
        writeln!(out, "{}", ctx.config.paths.repository.display())?;
    }
    for tap in &named {
        let lower = tap.to_lowercase();
        let Some((user, repo)) = lower
            .split_once('/')
            .filter(|(user, repo)| !user.is_empty() && !repo.is_empty() && !repo.contains('/'))
        else {
            bail!("Invalid tap name: {tap}. A tap name is USER/REPO, for example `homebrew/core`");
        };
        let repo = repo
            .strip_prefix("homebrew-")
            .or_else(|| repo.strip_prefix("linuxbrew-"))
            .unwrap_or(repo);
        writeln!(
            out,
            "{}",
            ctx.config
                .paths
                .taps()
                .join(user)
                .join(format!("homebrew-{repo}"))
                .display()
        )?;
    }
    Ok(0)
}

pub fn taps(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    args.named()?;
    println!("{}", ctx.config.paths.taps().display());
    Ok(0)
}

/// The build environment ferment would use, in brew's `--env` format.
/// ferment has no superenv shims, so the values are the plain compiler
/// setup rather than brew's shim paths.
pub fn env(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let plain = args.flag(&["--plain"]);
    let shell_arg = args.value("--shell");
    args.named()?;
    let prefix = ctx.config.paths.prefix.display().to_string();
    let jobs = std::env::var("HOMEBREW_MAKE_JOBS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, usize::from));
    let mut vars = vec![
        ("CC", "clang".to_owned()),
        ("CXX", "clang++".to_owned()),
        ("OBJC", "clang".to_owned()),
        ("OBJCXX", "clang++".to_owned()),
        ("HOMEBREW_CC", "clang".to_owned()),
        ("MAKEFLAGS", format!("-j{jobs}")),
        ("CMAKE_PREFIX_PATH", prefix.clone()),
        ("HOMEBREW_MAKE_JOBS", jobs.to_string()),
        ("ACLOCAL_PATH", format!("{prefix}/share/aclocal")),
        ("PATH", "/usr/bin:/bin:/usr/sbin:/sbin".to_owned()),
    ];
    if !ctx.config.platform.is_macos() {
        vars.retain(|(key, _)| !key.starts_with("OBJC"));
    }
    let tty = ferment_core::query::term::stdout_is_tty();
    let shell = match shell_arg.as_deref() {
        _ if plain => None,
        None if tty => None,
        None => Some("bash".to_owned()),
        Some("auto") => Some(
            std::env::var("SHELL")
                .unwrap_or_default()
                .rsplit('/')
                .next()
                .unwrap_or("bash")
                .to_owned(),
        ),
        Some(path) => Some(
            path.rsplit('/')
                .next()
                .unwrap_or(path)
                .trim_start_matches('-')
                .to_owned(),
        ),
    };
    let quote = |value: &str| {
        if value
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || "-_./:=+@,%".contains(ch))
        {
            value.to_owned()
        } else {
            format!("'{}'", value.replace('\'', "'\\''"))
        }
    };
    let mut out = std::io::stdout().lock();
    for (key, value) in &vars {
        match shell.as_deref() {
            None => {
                if !matches!(*key, "CC" | "CXX" | "OBJC" | "OBJCXX") {
                    writeln!(out, "{key}: {value}")?;
                }
            }
            Some("fish") => writeln!(out, "set -gx {key} {}", quote(value))?,
            Some("csh" | "tcsh") => writeln!(out, "setenv {key} {};", quote(value))?,
            Some("pwsh" | "pwsh-preview") => {
                writeln!(out, "$env:{key} = '{}'", value.replace('\'', "''"))?
            }
            Some(_) => writeln!(out, "export {key}={}", quote(value))?,
        }
    }
    Ok(0)
}

pub fn version(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let _ = ctx;
    args.named()?;
    println!(
        "Homebrew {HOMEBREW_COMPAT_VERSION}\nferment {}",
        env!("CARGO_PKG_VERSION")
    );
    Ok(0)
}

pub fn config(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    args.named()?;
    let platform = ctx.config.platform.clone();
    let paths = ctx.config.paths.clone();
    let generated = ctx
        .index()
        .ok()
        .map(|index| index.meta.generated_at)
        .filter(|seconds| *seconds > 0)
        .and_then(|seconds| ferment_core::query::term::utc_time(seconds, "%d %b %H:%M UTC"))
        .unwrap_or_else(|| "N/A".to_owned());
    let mut out = std::io::stdout().lock();
    writeln!(
        out,
        "HOMEBREW_VERSION: {HOMEBREW_COMPAT_VERSION} (ferment {})",
        env!("CARGO_PKG_VERSION")
    )?;
    writeln!(out, "ORIGIN: https://github.com/racetozero/ferment")?;
    writeln!(out, "Core tap JSON: {generated}")?;
    writeln!(out, "Core cask tap JSON: {generated}")?;
    writeln!(out, "HOMEBREW_PREFIX: {}", paths.prefix.display())?;
    let mut env_vars: Vec<(String, String)> = std::env::vars()
        .filter(|(key, value)| {
            key.starts_with("HOMEBREW_") && !value.is_empty() && key != "HOMEBREW_PREFIX"
        })
        .collect();
    env_vars.sort();
    for (key, value) in env_vars {
        let shown = if key.starts_with("HOMEBREW_NO_") || key == "HOMEBREW_DEVELOPER" {
            "set".to_owned()
        } else {
            value
        };
        writeln!(out, "{key}: {shown}")?;
    }
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    writeln!(out, "CPU: {cores}-core 64-bit {}", platform.arch_name())?;
    match platform.macos_version {
        Some((major, minor)) => writeln!(out, "macOS: {major}.{minor}-{}", platform.arch_name())?,
        None => writeln!(out, "OS: Linux-{}", platform.arch_name())?,
    }
    writeln!(out, "Bottle tag: {}", platform.bottle_tag())?;
    Ok(0)
}

// Move only our entries to the front, preserving the user's order and empty
// fields. An unset PATH must not gain an empty field (the current directory).
const ZSH_PATHS: &str = r#"[[ -v PATH ]] || path=();
[[ -v FPATH ]] || fpath=();
path=("$HOMEBREW_PREFIX/sbin" "${path[@]:#"$HOMEBREW_PREFIX/sbin"}");
path=("$HOMEBREW_PREFIX/bin" "${path[@]:#"$HOMEBREW_PREFIX/bin"}");
fpath=("$HOMEBREW_PREFIX/share/zsh/site-functions" "${fpath[@]:#"$HOMEBREW_PREFIX/share/zsh/site-functions"}");
export PATH FPATH;"#;

pub fn shellenv(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let named = args.named()?;
    let prefix = ctx.config.paths.prefix.display().to_string();
    let cellar = ctx.config.paths.cellar.display().to_string();
    let repository = ctx.config.paths.repository.display().to_string();
    let path = std::env::var("PATH").unwrap_or_default();
    if format!("{path}:").starts_with(&format!("{prefix}/bin:{prefix}/sbin:")) {
        return Ok(0);
    }
    let shell = match named.first() {
        Some(shell) => shell.clone(),
        None => {
            let ppid = std::os::unix::process::parent_id();
            // Minimal Linux systems have no `ps` (procps), but always /proc.
            let parent = if cfg!(target_os = "macos") {
                std::process::Command::new("/bin/ps")
                    .args(["-p", &ppid.to_string(), "-c", "-o", "comm="])
                    .stderr(std::process::Stdio::null())
                    .output()
                    .ok()
                    .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
                    .unwrap_or_default()
            } else {
                std::fs::read_to_string(format!("/proc/{ppid}/comm"))
                    .map(|comm| comm.trim().to_owned())
                    .unwrap_or_default()
            };
            if parent.is_empty() {
                std::env::var("SHELL")
                    .unwrap_or_default()
                    .rsplit('/')
                    .next()
                    .unwrap_or("")
                    .to_owned()
            } else {
                parent
            }
        }
    };
    let text = match shell.as_str() {
        "fish" | "-fish" => format!(
            "set --global --export HOMEBREW_PREFIX \"{prefix}\";\n\
             set --global --export HOMEBREW_CELLAR \"{cellar}\";\n\
             set --global --export HOMEBREW_REPOSITORY \"{repository}\";\n\
             fish_add_path --global --move --path \"{prefix}/bin\" \"{prefix}/sbin\";\n\
             if test -n \"$MANPATH\"; set --global --export MANPATH (string replace --regex '^:*(.*?):*$' ':$1' -- \"$MANPATH\"); end;\n\
             if not set --query INFOPATH; set INFOPATH ''; end; set --global --export INFOPATH \"{prefix}/share/info\" $INFOPATH;\n"
        ),
        "csh" | "-csh" | "tcsh" | "-tcsh" => format!(
            "setenv HOMEBREW_PREFIX {prefix};\n\
             setenv HOMEBREW_CELLAR {cellar};\n\
             setenv HOMEBREW_REPOSITORY {repository};\n\
             setenv PATH \"{prefix}/bin:{prefix}/sbin:$PATH\";\n\
             test ${{?MANPATH}} -eq 1 && test -n \"${{MANPATH}}\" && setenv MANPATH :`printf '%s' \"${{MANPATH}}\" | /usr/bin/sed -e 's/^:*//' -e 's/:*$//'`;\n\
             test ${{?INFOPATH}} -eq 1 || setenv INFOPATH '';\n\
             setenv INFOPATH \"{prefix}/share/info:${{INFOPATH}}\";\n"
        ),
        "pwsh" | "-pwsh" | "pwsh-preview" | "-pwsh-preview" => format!(
            "[System.Environment]::SetEnvironmentVariable('HOMEBREW_PREFIX','{prefix}',[System.EnvironmentVariableTarget]::Process)\n\
             [System.Environment]::SetEnvironmentVariable('HOMEBREW_CELLAR','{cellar}',[System.EnvironmentVariableTarget]::Process)\n\
             [System.Environment]::SetEnvironmentVariable('HOMEBREW_REPOSITORY','{repository}',[System.EnvironmentVariableTarget]::Process)\n\
             [System.Environment]::SetEnvironmentVariable('PATH',$('{prefix}/bin:{prefix}/sbin:'+$ENV:PATH),[System.EnvironmentVariableTarget]::Process)\n\
             if (${{ENV:MANPATH}}) {{ [System.Environment]::SetEnvironmentVariable('MANPATH',(':'+${{ENV:MANPATH}}.Trim(':')),[System.EnvironmentVariableTarget]::Process) }}\n\
             [System.Environment]::SetEnvironmentVariable('INFOPATH',('{prefix}/share/info:'+${{ENV:INFOPATH}}),[System.EnvironmentVariableTarget]::Process)\n"
        ),
        other => {
            let paths = if matches!(other, "zsh" | "-zsh") {
                ZSH_PATHS.to_owned()
            } else {
                format!("export PATH=\"{prefix}/bin:{prefix}/sbin${{PATH+:$PATH}}\";")
            };
            format!(
                "export HOMEBREW_PREFIX=\"{prefix}\";\n\
                 export HOMEBREW_CELLAR=\"{cellar}\";\n\
                 export HOMEBREW_REPOSITORY=\"{repository}\";\n\
                 {paths}\n\
                 [ -z \"${{MANPATH-}}\" ] || {{ export MANPATH=\"${{MANPATH%\"${{MANPATH##*[!:]}}\"}}\"; export MANPATH=\":${{MANPATH#\"${{MANPATH%%[!:]*}}\"}}\"; }};\n\
                 case \":${{INFOPATH-}}:\" in\n\
                 *\":$HOMEBREW_PREFIX/share/info:\"*) ;;\n\
                 *) INFOPATH=\"$HOMEBREW_PREFIX/share/info:${{INFOPATH-}}\" ;;\n\
                 esac;\n\
                 export INFOPATH;\n"
            )
        }
    };
    std::io::stdout().lock().write_all(text.as_bytes())?;
    Ok(0)
}

/// brew's built-in aliases; `commands` hides them unless `--include-aliases`.
const ALIASES: &[&str] = &[
    "--config",
    "--repo",
    "-S",
    "-v",
    "abv",
    "environment",
    "homepage",
    "instal",
    "ln",
    "ls",
    "post_install",
    "remove",
    "rm",
    "uninstal",
    "up",
];

pub fn commands(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let include_aliases = args.flag(&["--include-aliases"]);
    args.named()?;
    let mut names: Vec<&str> = super::command_names()
        .filter(|name| include_aliases || !ALIASES.contains(name))
        .collect();
    names.sort_unstable();
    names.dedup();
    let mut out = std::io::stdout().lock();
    if ctx.quiet {
        for name in names {
            writeln!(out, "{name}")?;
        }
        return Ok(0);
    }
    let items: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
    writeln!(
        out,
        "{}",
        ferment_core::query::term::ohai_title("Built-in commands")
    )?;
    write!(out, "{}", ferment_core::query::term::columns(&items))?;
    Ok(0)
}

/// Full names of the third-party tap items the trust store allows. Like
/// brew, warn once per tap that has items the store does not trust.
fn trusted_tap_items(paths: &ferment_core::config::Paths, casks: bool, key: &str) -> Vec<String> {
    let (taps, items) = names::trust_store(key);
    let mut trusted_names = Vec::new();
    let mut untrusted_taps = Vec::new();
    for item in names::tap_items(paths, casks) {
        let full = item.full_name();
        if items.contains(&full) || taps.contains(&item.tap) {
            trusted_names.push(full);
        } else if !untrusted_taps.contains(&item.tap) {
            untrusted_taps.push(item.tap);
        }
    }
    untrusted_taps.sort();
    if std::env::var_os("HOMEBREW_COMPLETION").is_none() {
        for tap in untrusted_taps {
            ferment_core::ui::warn(&format!(
                "Skipping {tap} because it is not trusted. Run `fm trust {tap}` to trust it."
            ));
        }
    }
    trusted_names
}

fn print_names(core: Vec<&str>, tap_items: Vec<String>) -> Result<u8> {
    // Trusted tap items appear under their full and their short names, sorted
    // like `sort -uf`: upper-cased bytes, case-insensitive duplicates dropped.
    let mut all: Vec<&str> = core;
    all.extend(tap_items.iter().map(String::as_str));
    all.extend(
        tap_items
            .iter()
            .map(|full| full.rsplit('/').next().unwrap_or(full)),
    );
    all.sort_by_key(|name| name.to_ascii_uppercase());
    all.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for name in all {
        writeln!(out, "{name}")?;
    }
    out.flush()?;
    Ok(0)
}

pub fn formulae(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    args.named()?;
    let paths = ctx.config.paths.clone();
    let tap_items = trusted_tap_items(&paths, false, "trustedformulae");
    let index = ctx.index()?;
    print_names(
        (0..index.formula_count())
            .map(|id| index.formula_name(id))
            .collect(),
        tap_items,
    )
}

pub fn casks(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    args.named()?;
    let paths = ctx.config.paths.clone();
    let tap_items = trusted_tap_items(&paths, true, "trustedcasks");
    let index = ctx.index()?;
    print_names(
        (0..index.cask_count())
            .map(|id| index.cask_token(id))
            .collect(),
        tap_items,
    )
}
