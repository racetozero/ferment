//! `doctor`: brew's most useful diagnostic checks, with brew's warning text,
//! plus two ferment checks (stale staging directories, an old package index).
//! Exits 1 when any check finds a problem.

use super::Ctx;
use crate::args::Args;
use anyhow::{Context as _, Result};
use ferment_core::cellar;
use ferment_core::config::{Os, Paths};
use ferment_core::index::{self, formula_flags};
use ferment_core::services::sh_quote;
use ferment_core::ui;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::io::IsTerminal as _;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// How to fix a finding: free text, and the commands it suggests.
struct Remediation {
    text: String,
    commands: Vec<String>,
}

struct Finding {
    text: String,
    tier: u8,
    affects: Vec<String>,
    remediation: Option<Remediation>,
}

impl Finding {
    fn new(text: impl Into<String>, remediation: Option<Remediation>) -> Finding {
        Finding {
            text: text.into(),
            tier: 1,
            affects: Vec::new(),
            remediation,
        }
    }

    /// brew's `Finding#to_s`: the text, a newline and the stripped remediation.
    fn render(&self) -> String {
        let remediation = match &self.remediation {
            None => String::new(),
            Some(r) if r.text.is_empty() && r.commands.is_empty() => String::new(),
            Some(r) if !r.text.is_empty() => r.text.clone(),
            Some(r) => format!(
                "You can solve this by running:\n  {}",
                r.commands.join("\n  ")
            ),
        };
        format!("{}\n{}", self.text, remediation.trim())
            .trim_end()
            .to_owned()
    }

    fn to_json(&self) -> Value {
        json!({
            "text": self.text,
            "tier": self.tier,
            "affects": self.affects,
            "links": [],
            "remediation": self.remediation.as_ref().map(|r| json!({"commands": r.commands, "text": r.text})),
        })
    }
}

/// brew's `append_indented_list`.
fn indented(list: impl IntoIterator<Item = impl std::fmt::Display>, heading: &str) -> String {
    let mut out = heading.to_owned();
    for item in list {
        out.push_str(&format!("  {item}\n"));
    }
    out
}

fn remediation(text: String, commands: Vec<String>) -> Option<Remediation> {
    Some(Remediation { text, commands })
}

/// Facts every check may need, gathered once.
struct Doctor<'a> {
    ctx: &'a mut Ctx,
    paths: Paths,
    path_entries: Vec<String>,
    uid: u32,
    groups: Option<Vec<u32>>,
}

impl Doctor<'_> {
    /// `access(W_OK)` from the mode bits: owner, group (from `id -G`, asked
    /// once and only when needed) or everyone.
    fn writable(&mut self, path: &Path) -> bool {
        let Ok(meta) = std::fs::metadata(path) else {
            return false;
        };
        let mode = meta.permissions().mode();
        if self.uid == 0 || (meta.uid() == self.uid && mode & 0o200 != 0) || mode & 0o002 != 0 {
            return true;
        }
        if mode & 0o020 == 0 {
            return false;
        }
        let groups = self.groups.get_or_insert_with(|| {
            std::process::Command::new("id")
                .arg("-G")
                .output()
                .map(|out| {
                    String::from_utf8_lossy(&out.stdout)
                        .split_whitespace()
                        .filter_map(|gid| gid.parse().ok())
                        .collect()
                })
                .unwrap_or_default()
        });
        groups.contains(&meta.gid())
    }

    /// `Keg.must_exist_subdirectories` plus `libexec` when present.
    fn prefix_subdirectories(&self) -> Vec<PathBuf> {
        let prefix = &self.paths.prefix;
        let mut dirs: Vec<PathBuf> = [
            "bin",
            "etc",
            "include",
            "lib",
            "opt",
            "sbin",
            "share",
            "var/homebrew/linked",
        ]
        .iter()
        .map(|dir| prefix.join(dir))
        .collect();
        if prefix.join("libexec").is_dir() {
            dirs.push(prefix.join("libexec"));
        }
        dirs
    }

    /// `printf '%s\n' export\ PATH\=... >> ~/.zshrc` for the user's shell.
    fn path_remediation(&self, path: &str) -> Option<Remediation> {
        let shell = std::env::var("SHELL").unwrap_or_default();
        let shell = Path::new(&shell)
            .file_name()
            .map(|name| {
                name.to_string_lossy()
                    .split('-')
                    .next()
                    .unwrap_or("")
                    .to_owned()
            })
            .unwrap_or_default();
        let home = std::env::var("HOME").unwrap_or_default();
        let profile = match shell.as_str() {
            "bash" if Path::new(&home).join(".bash_profile").exists() => {
                format!("{home}/.bash_profile")
            }
            "bash" | "sh" => "~/.profile".to_owned(),
            "zsh" => match std::env::var("HOMEBREW_ZDOTDIR") {
                Ok(dir) if !dir.is_empty() => format!("{dir}/.zshrc"),
                _ => "~/.zshrc".to_owned(),
            },
            "ksh" | "mksh" => "~/.kshrc".to_owned(),
            "csh" => "~/.cshrc".to_owned(),
            "tcsh" => "~/.tcshrc".to_owned(),
            _ => "~/.profile".to_owned(),
        };
        let command = match shell.as_str() {
            "fish" => format!("fish_add_path {}", sh_quote(path)),
            "csh" | "tcsh" => format!(
                "printf '%s\\n' {} >> {}",
                sh_quote(&format!("setenv PATH {}:$PATH", sh_quote(path))),
                sh_quote(&profile)
            ),
            _ => format!(
                "printf '%s\\n' {} >> {}",
                sh_quote(&format!("export PATH={}:$PATH", sh_quote(path))),
                sh_quote(&profile)
            ),
        };
        remediation(
            format!("Consider setting your PATH for example like so:\n  {command}\n"),
            vec![command],
        )
    }

    fn prefix_bin(&self) -> String {
        self.paths.prefix.join("bin").to_string_lossy().into_owned()
    }

    fn installed_core(&mut self) -> Vec<(String, cellar::Keg)> {
        cellar::installed_formulae(&self.paths)
            .into_iter()
            .filter_map(|name| {
                let keg = cellar::current_keg(&self.paths, &name)?;
                let tap = keg
                    .receipt()
                    .and_then(|receipt| receipt.tap().map(str::to_owned));
                tap.is_none_or(|tap| tap == "homebrew/core")
                    .then_some((name, keg))
            })
            .collect()
    }
}

type Check = fn(&mut Doctor<'_>) -> Option<Finding>;

/// Every check, sorted by name like brew's `Checks#all`.
const CHECKS: &[(&str, Check)] = &[
    ("check_access_directories", check_access_directories),
    ("check_deprecated_disabled", check_deprecated_disabled),
    ("check_exist_directories", check_exist_directories),
    ("check_ferment_index_age", check_ferment_index_age),
    ("check_ferment_stale_staging", check_ferment_stale_staging),
    ("check_for_broken_symlinks", check_for_broken_symlinks),
    ("check_for_config_scripts", check_for_config_scripts),
    (
        "check_for_installed_developer_tools",
        check_for_installed_developer_tools,
    ),
    (
        "check_for_unlinked_but_not_keg_only",
        check_for_unlinked_but_not_keg_only,
    ),
    ("check_homebrew_prefix", check_homebrew_prefix),
    ("check_missing_deps", check_missing_deps),
    ("check_multiple_cellars", check_multiple_cellars),
    ("check_tmpdir", check_tmpdir),
    ("check_tmpdir_sticky_bit", check_tmpdir_sticky_bit),
    ("check_user_path_1", check_user_path_1),
    ("check_user_path_2", check_user_path_2),
    ("check_user_path_3", check_user_path_3),
];

/// Checks brew runs last because they are slow.
const SLOW_CHECKS: [&str; 2] = ["check_for_broken_symlinks", "check_missing_deps"];

pub fn doctor(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let list_checks = args.flag(&["--list-checks"]);
    let json_output = args.flag(&["--json"]);
    args.flag(&["--audit-debug", "-D"]);
    let named = args.named()?;
    if list_checks {
        for (name, _) in CHECKS {
            println!("{name}");
        }
        return Ok(0);
    }
    let methods: Vec<String> = if named.is_empty() {
        CHECKS
            .iter()
            .map(|(name, _)| *name)
            .filter(|name| !SLOW_CHECKS.contains(name))
            .chain(SLOW_CHECKS)
            .map(str::to_owned)
            .collect()
    } else {
        named
    };
    let uid = tempfile::tempfile_in(&ctx.config.paths.temp)
        .or_else(|_| tempfile::tempfile())
        .and_then(|file| file.metadata())
        .map(|meta| meta.uid())
        .context(
            "create a temporary file to find the current user id. Check that TMPDIR is writable",
        )?;
    let paths = ctx.config.paths.clone();
    let mut path_entries: Vec<String> = Vec::new();
    for entry in std::env::var("PATH").unwrap_or_default().split(':') {
        if !path_entries.iter().any(|seen| seen == entry) {
            path_entries.push(entry.to_owned());
        }
    }
    let debug = ctx.debug;
    let quiet = ctx.quiet || args.quiet;
    let mut doctor = Doctor {
        ctx,
        paths,
        path_entries,
        uid,
        groups: None,
    };
    let mut failed = false;
    let mut findings: Vec<Finding> = Vec::new();
    let mut first_warning = true;
    for method in &methods {
        if debug {
            eprintln!("==> Checking {method}");
        }
        let Some((_, check)) = CHECKS.iter().find(|(name, _)| name == method) else {
            ui::error(&format!(
                "No check available by the name: {method}. Run `fm doctor --list-checks` to see the checks ferment has"
            ));
            failed = true;
            continue;
        };
        let Some(finding) = check(&mut doctor) else {
            continue;
        };
        failed = true;
        if !json_output {
            if first_warning && !quiet {
                let (bold, reset) = if std::io::stderr().is_terminal() && ui::stderr_color() {
                    ("\x1b[1m", "\x1b[0m")
                } else {
                    ("", "")
                };
                eprintln!(
                    "{bold}Please note that these warnings are just used to help the Homebrew maintainers\nwith debugging if you file an issue. If everything you use Homebrew for is\nworking fine: please don't worry or file an issue; just ignore this. Thanks!{reset}"
                );
            }
            eprintln!();
            ui::warn(&finding.render());
            first_warning = false;
        }
        findings.push(finding);
    }
    let tier = findings
        .iter()
        .map(|finding| finding.tier)
        .max()
        .unwrap_or(1);
    if json_output {
        let out = json!({
            "tier": tier,
            "findings": findings.iter().map(Finding::to_json).collect::<Vec<_>>(),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(u8::from(failed));
    }
    if quiet {
        return Ok(u8::from(failed));
    }
    if !failed {
        println!("Your system is ready to brew.");
    } else if tier > 1 {
        print!(
            "This is a Tier {tier} configuration:\n  https://docs.brew.sh/Support-Tiers#tier-{tier}\nPlease do not file Homebrew issues for problems specific to Tier {tier}.\nAsk the community on Homebrew Discussions:\n  https://github.com/orgs/Homebrew/discussions\n"
        );
    }
    Ok(u8::from(failed))
}

fn check_access_directories(doctor: &mut Doctor<'_>) -> Option<Finding> {
    let prefix = doctor.paths.prefix.clone();
    let mut dirs: BTreeSet<PathBuf> = [
        "etc/bash_completion.d",
        "lib/cps",
        "lib/pkgconfig",
        "share/aclocal",
        "share/doc",
        "share/info",
        "share/locale",
        "share/man",
        "share/man/man1",
        "share/man/man2",
        "share/man/man3",
        "share/man/man4",
        "share/man/man5",
        "share/man/man6",
        "share/man/man7",
        "share/man/man8",
        "share/cps",
        "share/zsh",
        "share/zsh/site-functions",
        "share/fish",
        "share/fish/vendor_completions.d",
        "share/fish/vendor_functions.d",
        "share/pwsh",
        "share/pwsh/completions",
        "var/log",
    ]
    .iter()
    .map(|dir| prefix.join(dir))
    .collect();
    dirs.extend(doctor.prefix_subdirectories());
    dirs.extend([
        doctor.paths.cache.clone(),
        doctor.paths.cellar.clone(),
        doctor.paths.locks(),
        doctor.paths.logs.clone(),
        doctor.paths.repository.clone(),
    ]);
    if let Ok(entries) = std::fs::read_dir(prefix.join("lib")) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with("python") {
                let site = entry.path().join("site-packages");
                if site.exists() {
                    dirs.insert(site);
                }
            }
        }
    }
    let not_writable: Vec<String> = dirs
        .into_iter()
        .filter(|dir| dir.exists())
        .filter(|dir| !doctor.writable(dir))
        .map(|dir| dir.to_string_lossy().into_owned())
        .collect();
    if not_writable.is_empty() {
        return None;
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "$(whoami)".to_owned());
    let joined = not_writable.join(" ");
    let commands = vec![
        format!("sudo chown -R {user} {joined}"),
        format!("chmod u+w {joined}"),
    ];
    Some(Finding::new(
        indented(
            &not_writable,
            "The following directories are not writable by your user:\n",
        ),
        remediation(
            indented(
                &commands,
                "You should change the ownership of these directories to your user,\nand make sure that you have write permission.\n",
            ),
            commands,
        ),
    ))
}

fn check_exist_directories(doctor: &mut Doctor<'_>) -> Option<Finding> {
    let prefix = doctor.paths.prefix.clone();
    if doctor.writable(&prefix) {
        return None;
    }
    let mut dirs = doctor.prefix_subdirectories();
    dirs.retain(|dir| !dir.ends_with("libexec"));
    dirs.push(doctor.paths.cellar.clone());
    dirs.sort();
    let missing: Vec<String> = dirs
        .into_iter()
        .filter(|dir| !dir.exists())
        .map(|dir| dir.to_string_lossy().into_owned())
        .collect();
    if missing.is_empty() {
        return None;
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "$(whoami)".to_owned());
    let commands = vec![
        format!("sudo mkdir -p {}", missing.join(" ")),
        format!("sudo chown -R {user} {}", missing.join(" ")),
    ];
    Some(Finding::new(
        indented(&missing, "The following directories do not exist:\n"),
        remediation(
            indented(
                &commands,
                "You should create these directories and change their ownership to your user.\n",
            ),
            commands,
        ),
    ))
}

/// Walk `dir` without following directory symlinks and collect symlinks
/// whose target does not exist. Subdirectories go to `subdirs` when given
/// (to spread the walk over threads), else they are walked here.
fn broken_symlinks_in(
    dir: &Path,
    found: &mut Vec<PathBuf>,
    mut subdirs: Option<&mut Vec<PathBuf>>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if kind.is_symlink() {
            if !path.exists() {
                found.push(path);
            }
        } else if kind.is_dir() {
            match subdirs.as_deref_mut() {
                Some(subdirs) => subdirs.push(path),
                None => broken_symlinks_in(&path, found, None),
            }
        }
    }
}

/// Every broken symlink under `dirs`, in brew's depth-first sorted order
/// (`Path` ordering compares by component, which is that order).
fn broken_symlinks(dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut tasks = Vec::new();
    for dir in dirs {
        broken_symlinks_in(dir, &mut found, Some(&mut tasks));
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let threads = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .min(16);
    std::thread::scope(|scope| {
        let handles: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut found = Vec::new();
                    loop {
                        let at = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        let Some(dir) = tasks.get(at) else { break };
                        broken_symlinks_in(dir, &mut found, None);
                    }
                    found
                })
            })
            .collect();
        for handle in handles {
            found.extend(handle.join().unwrap_or_default());
        }
    });
    found.sort();
    found
}

fn check_for_broken_symlinks(doctor: &mut Doctor<'_>) -> Option<Finding> {
    let broken: Vec<String> = broken_symlinks(&doctor.prefix_subdirectories())
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    if broken.is_empty() {
        return None;
    }
    let mut finding = Finding::new(
        indented(&broken, "Broken symlinks were found:\n"),
        remediation(
            "Remove them with `fm cleanup`\n".to_owned(),
            vec!["fm cleanup".to_owned()],
        ),
    );
    finding.affects = broken;
    Some(finding)
}

fn check_for_config_scripts(doctor: &mut Doctor<'_>) -> Option<Finding> {
    let cellar = &doctor.paths.cellar;
    if !cellar.exists() {
        return None;
    }
    let real_cellar = std::fs::canonicalize(cellar).unwrap_or_else(|_| cellar.clone());
    let prefix = doctor.paths.prefix.to_string_lossy().into_owned();
    let mut allow: Vec<String> = [
        "/bin",
        "/sbin",
        "/usr/bin",
        "/usr/sbin",
        "/usr/X11/bin",
        "/usr/X11R6/bin",
        "/opt/X11/bin",
        "/Applications/Server.app/Contents/ServerRoot/usr/bin",
        "/Applications/Server.app/Contents/ServerRoot/usr/sbin",
        "/opt/homebrew/bin",
        "/opt/homebrew/sbin",
        "/usr/local/bin",
        "/usr/local/sbin",
    ]
    .iter()
    .map(|dir| (*dir).to_owned())
    .collect();
    allow.push(format!("{prefix}/bin"));
    allow.push(format!("{prefix}/sbin"));
    let allow: Vec<String> = allow.iter().map(|dir| dir.to_lowercase()).collect();
    let mut scripts = Vec::new();
    for entry in &doctor.path_entries {
        if entry.is_empty() || allow.contains(&entry.to_lowercase()) || !Path::new(entry).is_dir() {
            continue;
        }
        let real = std::fs::canonicalize(entry).unwrap_or_else(|_| PathBuf::from(entry));
        if real.starts_with(&real_cellar) || real.starts_with(cellar) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(entry) else {
            continue;
        };
        let mut found: Vec<String> = files
            .flatten()
            .map(|file| file.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with("-config") && !name.starts_with('.'))
            .map(|name| format!("{entry}/{name}"))
            .collect();
        found.sort();
        scripts.extend(found);
    }
    if scripts.is_empty() {
        return None;
    }
    Some(Finding::new(
        indented(
            &scripts,
            "\"config\" scripts exist outside your system or Homebrew directories.\n`./configure` scripts often look for *-config scripts to determine if\nsoftware packages are installed, and which additional flags to use when\ncompiling and linking.\n\nHaving additional scripts in your path can confuse software installed via\nHomebrew if the config script overrides a system or Homebrew-provided\nscript of the same name. We found the following \"config\" scripts:\n",
        ),
        None,
    ))
}

fn has_clang(developer_dir: &Path) -> bool {
    developer_dir.join("usr/bin/clang").is_file()
        || developer_dir
            .join("Toolchains/XcodeDefault.xctoolchain/usr/bin/clang")
            .is_file()
}

fn check_for_installed_developer_tools(doctor: &mut Doctor<'_>) -> Option<Finding> {
    if doctor.ctx.config.platform.os != Os::Macos {
        return None;
    }
    let clt = Path::new("/Library/Developer/CommandLineTools/usr/bin/clang").is_file();
    let xcode = clt
        || std::process::Command::new("/usr/bin/xcode-select")
            .arg("-p")
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
            .is_some_and(|dir| has_clang(Path::new(&dir)));
    if xcode {
        return None;
    }
    Some(Finding::new(
        "No developer tools installed.\n",
        remediation(
            "Install the Command Line Tools:\n  xcode-select --install\n".to_owned(),
            Vec::new(),
        ),
    ))
}

fn check_for_unlinked_but_not_keg_only(doctor: &mut Doctor<'_>) -> Option<Finding> {
    let linked = doctor.paths.linked();
    let unlinked: Vec<String> = doctor
        .installed_core()
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| !linked.join(name).is_dir())
        .collect();
    if unlinked.is_empty() {
        return None;
    }
    let index = super::services::cached_index(doctor.ctx)?;
    // Formulae missing from the index (deleted or renamed) are skipped like
    // brew skips kegs of deleted formulae.
    let unlinked: Vec<String> = unlinked
        .into_iter()
        .filter(|name| {
            index
                .formula_id(name)
                .is_some_and(|id| index.formula_flags(id) & formula_flags::KEG_ONLY == 0)
        })
        .collect();
    if unlinked.is_empty() {
        return None;
    }
    let commands = unlinked
        .iter()
        .map(|name| format!("fm link {name}"))
        .collect();
    let mut finding = Finding::new(
        "You have unlinked kegs in your Cellar.\nLeaving kegs unlinked can lead to build-trouble and cause formulae that depend on\nthose kegs to fail to run properly once built.\n",
        remediation(indented(&unlinked, "Run `fm link` on these:\n"), commands),
    );
    finding.affects = unlinked;
    Some(finding)
}

fn check_deprecated_disabled(doctor: &mut Doctor<'_>) -> Option<Finding> {
    if !doctor.paths.cellar.exists() {
        return None;
    }
    let installed = doctor.installed_core();
    let index = super::services::cached_index(doctor.ctx)?;
    let flagged: Vec<(String, cellar::Keg)> = installed
        .iter()
        .filter(|(name, _)| {
            index.formula_id(name).is_some_and(|id| {
                index.formula_flags(id) & (formula_flags::DEPRECATED | formula_flags::DISABLED) != 0
            })
        })
        .cloned()
        .collect();
    if flagged.is_empty() {
        return None;
    }
    // Names other installed formulae depend on at run time.
    let mut needed: BTreeSet<String> = BTreeSet::new();
    for (_, keg) in &installed {
        for dep in keg
            .receipt()
            .and_then(|r| r.runtime_dependencies)
            .unwrap_or_default()
        {
            needed.insert(dep.full_name.rsplit('/').next().unwrap_or("").to_owned());
        }
    }
    let mut replacements = Vec::new();
    let mut dependencies = Vec::new();
    for (name, keg) in flagged {
        let as_dependency = keg.receipt().is_some_and(|receipt| !receipt.on_request());
        match (as_dependency, needed.contains(&name)) {
            // `fm autoremove` removes it; nothing to do.
            (true, false) => {}
            (true, true) => dependencies.push(name),
            (false, _) => replacements.push(name),
        }
    }
    if replacements.is_empty() && dependencies.is_empty() {
        return None;
    }
    let mut parts = Vec::new();
    if !replacements.is_empty() {
        parts.push(indented(
            &replacements,
            "You should find replacements for the following formulae:\n\n",
        ));
    }
    if !dependencies.is_empty() {
        parts.push(indented(
            &dependencies,
            "The following formulae are installed as dependencies:\n\n",
        ));
    }
    let mut finding = Finding::new(
        "Some installed formulae are deprecated or disabled.",
        remediation(parts.join("\n"), Vec::new()),
    );
    finding.affects = replacements.into_iter().chain(dependencies).collect();
    Some(finding)
}

fn check_homebrew_prefix(doctor: &mut Doctor<'_>) -> Option<Finding> {
    let default = Paths::default_prefix(&doctor.ctx.config.platform);
    let prefix = &doctor.paths.prefix;
    // Bottles relocate into prefixes no longer than the one they were built for.
    if *prefix == default || prefix.as_os_str().len() <= default.as_os_str().len() {
        return None;
    }
    let mut finding = Finding::new(
        format!(
            "Your Homebrew's prefix is not {}.\n\nSome of Homebrew's bottles (binary packages) cannot be used with this prefix.\n",
            default.display()
        ),
        remediation(
            "Consider uninstalling Homebrew and reinstalling into the default prefix.".to_owned(),
            Vec::new(),
        ),
    );
    finding.tier = 3;
    Some(finding)
}

fn check_missing_deps(doctor: &mut Doctor<'_>) -> Option<Finding> {
    let paths = doctor.paths.clone();
    if !paths.cellar.exists() {
        return None;
    }
    let present = |name: &str| paths.cellar.join(name).is_dir() || paths.opt().join(name).is_dir();
    let mut missing: Vec<(String, Vec<String>)> = Vec::new();
    for name in cellar::installed_formulae(&paths) {
        let Some(keg) = cellar::current_keg(&paths, &name) else {
            continue;
        };
        let receipt = keg.receipt();
        let full_name = match receipt.as_ref().and_then(|r| r.tap()) {
            Some(tap) if tap != "homebrew/core" => format!("{tap}/{name}"),
            _ => name.clone(),
        };
        let deps: Vec<String> = receipt
            .and_then(|receipt| receipt.runtime_dependencies)
            .unwrap_or_default()
            .into_iter()
            .map(|dep| dep.full_name)
            .filter(|full| !present(full.rsplit('/').next().unwrap_or(full)))
            .collect();
        if !deps.is_empty() {
            missing.push((full_name, deps));
        }
    }
    if missing.is_empty() {
        return None;
    }
    let all: BTreeSet<&String> = missing.iter().flat_map(|(_, deps)| deps).collect();
    let commands = vec![format!(
        "fm install --as-dependency {}",
        all.into_iter().cloned().collect::<Vec<_>>().join(" ")
    )];
    let lines: Vec<String> = missing
        .iter()
        .map(|(name, deps)| format!("{name}: {}", deps.join(" ")))
        .collect();
    let mut finding = Finding::new(
        indented(
            &lines,
            "Some installed formulae or casks are missing dependencies:\n",
        ),
        remediation(
            indented(
                &commands,
                "You should `fm install` the missing dependencies:\n",
            ),
            commands,
        ),
    );
    finding.affects = missing.into_iter().map(|(name, _)| name).collect();
    Some(finding)
}

fn check_multiple_cellars(doctor: &mut Doctor<'_>) -> Option<Finding> {
    let paths = &doctor.paths;
    if paths.prefix == paths.repository
        || !paths.repository.join("Cellar").exists()
        || !paths.prefix.join("Cellar").exists()
    {
        return None;
    }
    let command = format!("rm -rf {}/Cellar", paths.repository.display());
    Some(Finding::new(
        "You have multiple Cellars.\n",
        remediation(
            format!(
                "You should delete {}/Cellar:\n  {command}\n",
                paths.repository.display()
            ),
            vec![command],
        ),
    ))
}

fn check_tmpdir(_: &mut Doctor<'_>) -> Option<Finding> {
    let tmpdir = std::env::var("TMPDIR").ok()?;
    if Path::new(&tmpdir).is_dir() {
        return None;
    }
    Some(Finding::new(
        format!("TMPDIR {tmpdir:?} doesn't exist.\n"),
        None,
    ))
}

fn check_tmpdir_sticky_bit(doctor: &mut Doctor<'_>) -> Option<Finding> {
    let temp = &doctor.paths.temp;
    let mode = std::fs::metadata(temp).ok()?.permissions().mode();
    if mode & 0o777 != 0o777 || mode & 0o1000 != 0 {
        return None;
    }
    let command = format!("sudo chmod +t {}", temp.display());
    Some(Finding::new(
        format!(
            "{} is world-writable but does not have the sticky bit set.\n",
            temp.display()
        ),
        remediation(
            format!("To set it, run the following command:\n  {command}\n"),
            vec![command],
        ),
    ))
}

/// Whether `<prefix>/bin` and `<prefix>/sbin` are in PATH, and the tools in
/// `<prefix>/bin` shadowed by `/usr/bin` when `/usr/bin` comes first.
fn path_order(doctor: &Doctor<'_>) -> (bool, bool, Vec<String>) {
    let bin = doctor.prefix_bin();
    let sbin = doctor
        .paths
        .prefix
        .join("sbin")
        .to_string_lossy()
        .into_owned();
    let mut seen_bin = false;
    let mut seen_sbin = false;
    let mut conflicts = Vec::new();
    for entry in &doctor.path_entries {
        if entry == "/usr/bin" && !seen_bin && conflicts.is_empty() {
            let mut names: Vec<String> = std::fs::read_dir(&bin)
                .map(|entries| {
                    entries
                        .flatten()
                        .map(|entry| entry.file_name().to_string_lossy().into_owned())
                        .filter(|name| !name.starts_with('.'))
                        .filter(|name| Path::new("/usr/bin").join(name).exists())
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            conflicts = names;
        } else if *entry == bin {
            seen_bin = true;
        } else if *entry == sbin {
            seen_sbin = true;
        }
    }
    (seen_bin, seen_sbin, conflicts)
}

fn check_user_path_1(doctor: &mut Doctor<'_>) -> Option<Finding> {
    let (_, _, conflicts) = path_order(doctor);
    if conflicts.is_empty() {
        return None;
    }
    let bin = doctor.prefix_bin();
    Some(Finding::new(
        indented(
            &conflicts,
            &format!(
                "/usr/bin occurs before {bin} in your PATH.\nThis means that system-provided programs will be used instead of those\nprovided by Homebrew.\n\nThe following tools exist at both paths:\n"
            ),
        ),
        doctor.path_remediation(&bin),
    ))
}

fn check_user_path_2(doctor: &mut Doctor<'_>) -> Option<Finding> {
    if path_order(doctor).0 {
        return None;
    }
    Some(Finding::new(
        "Homebrew's \"bin\" was not found in your PATH.\n",
        doctor.path_remediation(&doctor.prefix_bin()),
    ))
}

fn check_user_path_3(doctor: &mut Doctor<'_>) -> Option<Finding> {
    if path_order(doctor).1 {
        return None;
    }
    let sbin = doctor.paths.prefix.join("sbin");
    let children: Vec<String> = std::fs::read_dir(&sbin)
        .ok()?
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    if children.is_empty() || children == [".keepme"] {
        return None;
    }
    Some(Finding::new(
        format!(
            "Homebrew's \"sbin\" was not found in your PATH but you have installed\nformulae that put executables in {}.\n",
            sbin.display()
        ),
        doctor.path_remediation(&sbin.to_string_lossy()),
    ))
}

/// Staging directories `var/homebrew/tmp/.cellar/ferment-<pid>` whose
/// install process is gone (ferment-specific).
fn check_ferment_stale_staging(doctor: &mut Doctor<'_>) -> Option<Finding> {
    let stale: Vec<String> = ferment_core::install::stale_staging(&doctor.paths)
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    if stale.is_empty() {
        return None;
    }
    let commands: Vec<String> = stale
        .iter()
        .map(|dir| format!("rm -rf {}", sh_quote(dir)))
        .collect();
    let mut finding = Finding::new(
        indented(
            &stale,
            "Staging directories of interrupted ferment installs were found:\n",
        ),
        remediation(
            indented(&commands, "No install is using them. Remove them with:\n"),
            commands,
        ),
    );
    finding.affects = stale;
    Some(finding)
}

/// The cached package index is more than 7 days old (ferment-specific).
fn check_ferment_index_age(doctor: &mut Doctor<'_>) -> Option<Finding> {
    let config = &doctor.ctx.config;
    let jws = index::jws_path(&config.paths.api_cache(), &config.platform.bottle_tag());
    let modified = std::fs::metadata(&jws)
        .and_then(|meta| meta.modified())
        .ok()?;
    let age = SystemTime::now().duration_since(modified).ok()?;
    if age <= Duration::from_secs(7 * 86_400) {
        return None;
    }
    Some(Finding::new(
        format!(
            "The package index {} is {} days old.\nVersions, dependencies and advisories shown by ferment may be out of date.\n",
            jws.display(),
            age.as_secs() / 86_400
        ),
        remediation(
            "Update it with:\n  fm update\n".to_owned(),
            vec!["fm update".to_owned()],
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_clang_in_both_developer_directory_layouts() {
        for relative in [
            "usr/bin/clang",
            "Toolchains/XcodeDefault.xctoolchain/usr/bin/clang",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let clang = dir.path().join(relative);
            std::fs::create_dir_all(clang.parent().unwrap()).unwrap();
            assert!(!has_clang(dir.path()));
            std::fs::write(clang, "").unwrap();
            assert!(has_clang(dir.path()), "missing {relative}");
        }
    }

    #[test]
    fn broken_symlinks_are_found_without_following_directory_links() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(bin.join("sub")).unwrap();
        std::fs::write(bin.join("real"), "x").unwrap();
        std::os::unix::fs::symlink("real", bin.join("good")).unwrap();
        std::os::unix::fs::symlink("missing", bin.join("sub/broken")).unwrap();
        // A link to a directory is not walked into.
        std::os::unix::fs::symlink(dir.path(), bin.join("loop")).unwrap();
        std::os::unix::fs::symlink("gone", bin.join("z-broken")).unwrap();
        assert_eq!(
            broken_symlinks(std::slice::from_ref(&bin)),
            [bin.join("sub/broken"), bin.join("z-broken")]
        );
    }

    #[test]
    fn findings_render_like_brew() {
        let finding = Finding::new(
            indented(["a", "b"], "Broken symlinks were found:\n"),
            remediation("Remove them with `fm cleanup`\n".into(), Vec::new()),
        );
        assert_eq!(
            finding.render(),
            "Broken symlinks were found:\n  a\n  b\n\nRemove them with `fm cleanup`"
        );
        let commands_only = Finding::new(
            "Text.",
            remediation(String::new(), vec!["fm link x".into()]),
        );
        assert_eq!(
            commands_only.render(),
            "Text.\nYou can solve this by running:\n  fm link x"
        );
        assert_eq!(Finding::new("Only text.\n", None).render(), "Only text.");
    }
}
