//! `uninstall` and `zap` directives, in brew's `ORDERED_DIRECTIVES` order.
//!
//! Directives that act on the system (`launchctl`, `quit`, `signal`,
//! `login_item`, `kext`, `script`, `pkgutil`, root-owned `delete`) are built
//! as [`SysCommand`] lists and run through [`system::run`], which prints
//! instead of running with `--dry-run`. `trash`, `rmdir` and user-owned
//! `delete` work in-process.

use super::artifacts::{Env, script_command};
use super::record::Artifact;
use super::system::{self, SysCommand};
use crate::ui;
use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::Value;
use std::cell::OnceCell;
use std::collections::HashMap;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

pub const ORDER: [&str; 11] = [
    "early_script",
    "launchctl",
    "quit",
    "signal",
    "login_item",
    "kext",
    "script",
    "pkgutil",
    "delete",
    "trash",
    "rmdir",
];

/// Paths brew never deletes (`MacOS.undeletable?`).
const UNDELETABLE: &[&str] = &[
    "/",
    "/Applications",
    "/Library",
    "/Library/Application Support",
    "/Library/Caches",
    "/Library/Extensions",
    "/Library/Fonts",
    "/Library/Frameworks",
    "/Library/LaunchAgents",
    "/Library/LaunchDaemons",
    "/Library/Logs",
    "/Library/Preferences",
    "/Library/PreferencePanes",
    "/Library/PrivilegedHelperTools",
    "/Library/QuickLook",
    "/Library/Receipts",
    "/Library/Services",
    "/Library/StartupItems",
    "/System",
    "/Users",
    "/bin",
    "/etc",
    "/opt",
    "/private",
    "/private/etc",
    "/private/tmp",
    "/private/var",
    "/sbin",
    "/tmp",
    "/usr",
    "/usr/bin",
    "/usr/lib",
    "/usr/local",
    "/usr/local/bin",
    "/usr/local/lib",
    "/usr/local/share",
    "/usr/sbin",
    "/usr/share",
    "/var",
];

pub(super) fn undeletable(path: &Path, home: &Path) -> bool {
    UNDELETABLE.iter().any(|item| path == Path::new(item))
        || path == home
        || [
            "Library",
            "Library/Application Support",
            "Library/Caches",
            "Library/Preferences",
            "Applications",
            "Desktop",
            "Documents",
            "Downloads",
            ".config",
            ".local",
        ]
        .iter()
        .any(|item| path == home.join(item))
}

/// Which directives of a stanza wait for the last pass.
fn deferred(stanza: &str) -> &'static [&'static str] {
    if stanza == "zap" {
        &["pkgutil", "delete", "trash", "rmdir"]
    } else {
        &["rmdir"]
    }
}

fn items(value: &Value) -> Vec<Value> {
    match value {
        Value::Array(list) => list.clone(),
        Value::Null => Vec::new(),
        other => vec![other.clone()],
    }
}

fn strings(value: &Value) -> Vec<String> {
    items(value)
        .iter()
        .filter_map(|item| item.as_str().map(str::to_owned))
        .collect()
}

/// Run one pass of directives over `stanzas`: the immediate ones when
/// `deferred_pass` is false, the deferred ones when true. Bundle ids of
/// apps that were quit are added to `quit`.
pub fn dispatch(
    env: &Env<'_>,
    stanzas: &[&Artifact],
    deferred_pass: bool,
    quit: &mut Vec<String>,
) -> Result<()> {
    let hosts = OnceCell::new();
    for directive in ORDER {
        for stanza in stanzas {
            if deferred(&stanza.key).contains(&directive) != deferred_pass {
                continue;
            }
            let Some(value) = stanza.kwargs.get(directive) else {
                continue;
            };
            let on_upgrade = strings(stanza.kwargs.get("on_upgrade").unwrap_or(&Value::Null));
            if env.upgrading
                && ((directive == "signal" && !on_upgrade.iter().any(|item| item == "signal"))
                    || directive == "login_item")
            {
                continue;
            }
            if directive == "quit" && env.options.no_quit {
                continue;
            }
            run_directive(env, directive, value, quit, &hosts)?;
        }
    }
    Ok(())
}

fn run_directive(
    env: &Env<'_>,
    directive: &str,
    value: &Value,
    quit: &mut Vec<String>,
    hosts: &OnceCell<Option<Hosts>>,
) -> Result<()> {
    let dry_run = env.options.dry_run;
    match directive {
        "early_script" | "script" => {
            for script in items(value) {
                run_script(env, &script)?;
            }
        }
        "launchctl" => {
            for label in strings(value) {
                for label in expand_launchctl_label(&label, dry_run)? {
                    ui::ohai(&format!("Removing launchctl service {label}"));
                    for sudo in [false, true] {
                        if sudo && !system::sudo_allowed() {
                            continue;
                        }
                        for command in launchctl_commands(&label, sudo, &env.home, dry_run)? {
                            system::run(&command, dry_run, false)?;
                        }
                    }
                }
            }
        }
        "quit" => {
            for id in strings(value) {
                if dry_run {
                    ui::ohai(&format!("Quitting application '{id}'..."));
                    system::run(&quit_command(&id), true, false)?;
                    continue;
                }
                if !app_running(&id) {
                    continue;
                }
                // The console belongs to root at the login window.
                let user = rustix::process::geteuid().as_raw();
                if user == 0
                    || std::fs::metadata("/dev/console")
                        .map(|meta| meta.uid())
                        .ok()
                        != Some(user)
                {
                    ui::warn(&format!(
                        "Not logged into a GUI; skipping quitting application ID '{id}'."
                    ));
                    continue;
                }
                if !can_stop(hosts, &id, &[], "quitting") {
                    continue;
                }
                ui::ohai(&format!("Quitting application '{id}'..."));
                // As brew does: ask again until the app is gone. A quit can
                // report an error while the app is already exiting, so only
                // Launch Services decides whether it quit.
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
                let mut error = String::new();
                let quit_confirmed = loop {
                    let ran = system::run(&quit_command(&id), false, false)?;
                    if !ran.success {
                        error = ran.stderr.trim().to_owned();
                    }
                    if running_state(&id) == Some(false) {
                        break true;
                    }
                    if std::time::Instant::now() >= deadline {
                        break false;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(500));
                };
                if !quit_confirmed {
                    let reason = if error.is_empty() {
                        String::new()
                    } else {
                        format!(" ({error})")
                    };
                    ui::warn(&format!(
                        "Application '{id}' did not quit{reason}. Quit it yourself and run the command again, or enable Automation access for your terminal in \"System Settings → Privacy & Security → Automation\"."
                    ));
                } else {
                    crate::ui::say(format_args!("Application '{id}' quit successfully."));
                    quit.push(id);
                }
            }
        }
        "signal" => {
            for (signal, id) in signal_pairs(value) {
                if dry_run {
                    crate::ui::say(format_args!(
                        "Would send {signal} to the processes of application ID '{id}'"
                    ));
                    continue;
                }
                let pids = pids_for(&id)?;
                if pids.is_empty() || !can_stop(hosts, &id, &pids, "signalling") {
                    continue;
                }
                let user = rustix::process::getuid().as_raw();
                let mut sent = false;
                for pid in pids {
                    // Check the real UID just before each signal; brew skips
                    // other users' processes without a warning.
                    let owner =
                        SysCommand::new("/bin/ps", &["-p", &pid.to_string(), "-o", "ruid="]);
                    if pid <= 1
                        || !system::run_checked(&owner, false, false)
                            .is_ok_and(|ran| ran.stdout.trim().parse::<u32>() == Ok(user))
                    {
                        continue;
                    }
                    ui::ohai(&format!("Signalling '{signal}' to application ID '{id}'"));
                    let command = SysCommand::new("/bin/kill", &["-s", &signal, &pid.to_string()]);
                    let result = system::run(&command, false, false)?;
                    if result.success {
                        sent = true;
                    } else {
                        ui::warn(&format!(
                            "Could not signal '{id}' (PID {pid}): {}",
                            result.stderr.trim()
                        ));
                    }
                }
                if sent {
                    std::thread::sleep(std::time::Duration::from_secs(3));
                }
            }
        }
        "login_item" => {
            for name in strings(value) {
                ui::ohai(&format!("Removing login item {name}"));
                system::run(&login_item_command(&name), dry_run, false)?;
            }
        }
        "kext" => {
            for id in strings(value) {
                ui::ohai(&format!("Unloading kernel extension {id}"));
                let loaded = system::run(
                    &SysCommand::new("/usr/sbin/kextstat", &["-l", "-b", &id]).sudo(true),
                    dry_run,
                    false,
                )?;
                if dry_run || !loaded.stdout.trim().is_empty() {
                    system::run(
                        &SysCommand::new("/sbin/kextunload", &["-b", &id]).sudo(true),
                        dry_run,
                        false,
                    )?;
                }
                let found = system::run(
                    &SysCommand::new("/usr/sbin/kextfind", &["-b", &id]).sudo(true),
                    dry_run,
                    false,
                )?;
                for path in found
                    .stdout
                    .lines()
                    .map(str::trim)
                    .filter(|line| line.starts_with('/'))
                {
                    ui::ohai(&format!("Removing kernel extension {path}"));
                    system::run(
                        &SysCommand::new("/bin/rm", &["-rf", path]).sudo(true),
                        dry_run,
                        false,
                    )?;
                }
            }
        }
        "pkgutil" => {
            ui::ohai("Uninstalling packages with `sudo` (which may request your password)...");
            for pattern in strings(value) {
                uninstall_packages(&pattern, |command| system::run(command, dry_run, false))?;
            }
        }
        "delete" => {
            let paths = resolve_paths(env, value)?;
            if paths.is_empty() {
                return Ok(());
            }
            ui::ohai(if dry_run {
                "Would remove files:"
            } else {
                "Removing files:"
            });
            for path in paths {
                crate::ui::say(format_args!("{}", path.display()));
                if undeletable(&path, &env.home) {
                    ui::warn(&format!(
                        "Skipping {}: it is a protected system location",
                        path.display()
                    ));
                    continue;
                }
                let parent = path.parent().unwrap_or(Path::new("/"));
                if dry_run {
                    continue;
                }
                if tempfile::tempfile_in(parent).is_err() {
                    system::run_checked(
                        &SysCommand::new("/bin/rm", &["-r", "-f", "--"])
                            .arg(path.to_string_lossy())
                            .sudo(true),
                        false,
                        false,
                    )?;
                } else {
                    super::guard(&path)?;
                    if path.is_dir() && !path.is_symlink() {
                        crate::install::make_writable_and_remove(&path)?;
                    } else {
                        std::fs::remove_file(&path)?;
                    }
                }
            }
        }
        "trash" => {
            let paths = resolve_paths(env, value)?;
            if paths.is_empty() {
                return Ok(());
            }
            ui::ohai(if dry_run {
                "Would trash files:"
            } else {
                "Trashing files:"
            });
            let mut failed = Vec::new();
            for path in paths {
                crate::ui::say(format_args!("{}", path.display()));
                if undeletable(&path, &env.home) {
                    failed.push(path);
                    continue;
                }
                if !dry_run && trash(&path, &env.home).is_err() {
                    failed.push(path);
                }
            }
            if !failed.is_empty() {
                ui::warn("The following files could not be trashed, please do so manually:");
                for path in failed {
                    eprintln!("{}", path.display());
                }
            }
        }
        "rmdir" => {
            let dirs: Vec<PathBuf> = resolve_paths(env, value)?
                .into_iter()
                .filter(|dir| dir.is_dir() && !dir.is_symlink())
                .collect();
            if dirs.is_empty() {
                return Ok(());
            }
            ui::ohai(if dry_run {
                "Would remove directories if empty:"
            } else {
                "Removing directories if empty:"
            });
            for dir in dirs {
                let shown = dir
                    .strip_prefix(&env.home)
                    .map(|rest| format!("~/{}", rest.display()))
                    .unwrap_or_else(|_| dir.display().to_string());
                crate::ui::say(format_args!("{shown}"));
                if !dry_run && !undeletable(&dir, &env.home) {
                    super::guard(&dir)?;
                    remove_if_empty(&dir);
                }
            }
        }
        _ => {}
    }
    Ok(())
}

fn run_script(env: &Env<'_>, script: &Value) -> Result<()> {
    let (command, must_succeed, _) = script_command(env, script)?;
    ui::ohai(&format!("Running uninstall script {}", command.program));
    if command.program.contains('/') && !Path::new(&command.program).exists() {
        if env.options.force {
            ui::warn(&format!(
                "uninstall script {} does not exist; skipping.",
                command.program
            ));
            return Ok(());
        }
        bail!(
            "uninstall script {} does not exist. Run `fm uninstall --cask --force {}` to remove the cask without it",
            command.program,
            env.token
        );
    }
    if !env.options.run_scripts && !env.options.dry_run {
        ui::warn(&format!(
            "Skipping the uninstall script {}: FERMENT_CASK_NO_SCRIPTS is set",
            command.program
        ));
        return Ok(());
    }
    let ran = system::run(&command, env.options.dry_run, true)?;
    if must_succeed && !ran.success {
        bail!(
            "the uninstall script {} failed. Run it yourself to see why: {}",
            command.program,
            command.display()
        );
    }
    if !env.options.dry_run {
        std::thread::sleep(std::time::Duration::from_secs(1));
    }
    Ok(())
}

/// Labels matching a `launchctl` wildcard, from `launchctl list`.
fn expand_launchctl_label(label: &str, dry_run: bool) -> Result<Vec<String>> {
    if !label.contains('*') || dry_run {
        return Ok(vec![label.to_owned()]);
    }
    let listed = system::run(&SysCommand::new("/bin/launchctl", &["list"]), false, false)?;
    let pattern: Vec<char> = label.chars().collect();
    Ok(listed
        .stdout
        .lines()
        .filter_map(|line| line.split('\t').nth(2))
        .filter(|name| {
            let name: Vec<char> = name.chars().collect();
            super::segment_matches(&pattern, &name)
        })
        .map(str::to_owned)
        .collect())
}

/// For one label and domain: look it up, remove it when present, and
/// delete its plist files. The lookup result decides whether `remove`
/// runs; in a dry run every command is listed.
pub fn launchctl_commands(
    label: &str,
    sudo: bool,
    home: &Path,
    dry_run: bool,
) -> Result<Vec<SysCommand>> {
    let check = SysCommand::new("/bin/launchctl", &["list", label]).sudo(sudo);
    let remove = SysCommand::new("/bin/launchctl", &["remove", label]).sudo(sudo);
    // Skip the root pass (and its password prompt) when there is no system
    // plist and launchd has no such system service, as brew does.
    if sudo && !dry_run {
        let has_plist = ["/Library/LaunchAgents", "/Library/LaunchDaemons"]
            .iter()
            .any(|dir| Path::new(dir).join(format!("{label}.plist")).exists());
        if !has_plist
            && !system::run(
                &SysCommand::new("/bin/launchctl", &["print", &format!("system/{label}")]),
                false,
                false,
            )?
            .success
        {
            return Ok(Vec::new());
        }
    }
    let found = dry_run || system::run(&check, false, false)?.success;
    let mut commands = if dry_run { vec![check] } else { Vec::new() };
    if found {
        commands.push(remove);
    }
    let dirs: Vec<PathBuf> = if sudo {
        vec![
            PathBuf::from("/Library/LaunchAgents"),
            PathBuf::from("/Library/LaunchDaemons"),
        ]
    } else {
        vec![
            home.join("Library/LaunchAgents"),
            home.join("Library/LaunchDaemons"),
        ]
    };
    for dir in dirs {
        let plist = dir.join(format!("{label}.plist"));
        if dry_run || plist.exists() {
            commands.push(
                SysCommand::new("/bin/rm", &["-f", "--"])
                    .arg(plist.to_string_lossy())
                    .sudo(sudo),
            );
        }
    }
    Ok(commands)
}

/// brew's quit script: exits 0 when the app quit, or was gone when asked.
/// The bundle id is an argument, never part of the script.
const QUIT_SCRIPT: &str = "'use strict';
ObjC.import('stdlib');
function run(argv) {
  var app = Application(argv[0]);
  try { app.quit(); } catch (err) { if (app.running()) { $.exit(1); } }
  $.exit(0);
}";

/// `osascript` running [`QUIT_SCRIPT`] for one bundle id.
pub fn quit_command(id: &str) -> SysCommand {
    SysCommand::new(
        "/usr/bin/osascript",
        &["-l", "JavaScript", "-e", QUIT_SCRIPT, id],
    )
}

pub fn login_item_command(name: &str) -> SysCommand {
    SysCommand::new(
        "/usr/bin/osascript",
        &[
            "-e",
            &format!(
                "tell application \"System Events\" to delete every login item whose name is \"{}\"",
                name.replace('"', "")
            ),
        ],
    )
}

/// Whether an app with this bundle id is running (read-only `lsappinfo`).
pub fn app_running(id: &str) -> bool {
    running_state(id) == Some(true)
}

fn running_state(id: &str) -> Option<bool> {
    let output = std::process::Command::new("/usr/bin/lsappinfo")
        .args(["find", &format!("bundleid={id}")])
        .stdin(std::process::Stdio::null())
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| !output.stdout.trim_ascii().is_empty())
}

/// Follow parents through shell and login processes. Missing rows and
/// cycles mean we cannot establish that it is safe to stop an app.
fn ancestors(listing: &str, mut pid: u32) -> Option<Vec<u32>> {
    let parents: HashMap<u32, u32> = listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            Some((fields.next()?.parse().ok()?, fields.next()?.parse().ok()?))
        })
        .collect();
    let mut pids = Vec::new();
    while pid > 1 {
        if pids.contains(&pid) {
            return None;
        }
        pids.push(pid);
        pid = *parents.get(&pid)?;
    }
    (pid == 1).then_some(pids)
}

struct Hosts {
    pids: Vec<u32>,
    bundles: Vec<String>,
}

impl Hosts {
    fn read() -> Option<Self> {
        let ps = system::run_checked(
            &SysCommand::new("/bin/ps", &["-axo", "pid=,ppid="]),
            false,
            false,
        )
        .ok()?;
        let pids = ancestors(&ps.stdout, std::process::id())?;
        // One Launch Services query for the whole chain. Processes without
        // an associated application produce no output.
        let mut info = SysCommand::new("/usr/bin/lsappinfo", &[]);
        for pid in &pids {
            info.args
                .extend(["info", "-only", "bundleid", "-app"].map(str::to_owned));
            info.args.push(pid.to_string());
        }
        let listing = system::run_checked(&info, false, false).ok()?;
        Self::from_listing(pids, &listing.stdout)
    }

    fn from_listing(pids: Vec<u32>, listing: &str) -> Option<Self> {
        // Even with -only, lsappinfo can emit an ASN header and other
        // fields for each application. Reject incomplete reports.
        let reports = listing
            .lines()
            .filter(|line| line.contains(" ASN:"))
            .count();
        let mut found = 0;
        let mut bundles = Vec::new();
        for value in listing
            .lines()
            .filter_map(|line| line.trim().strip_prefix("bundleID="))
        {
            found += 1;
            // Processes such as "Raycast Backend" have no bundle id; brew
            // skips them too.
            if value == "[ NULL ]" {
                continue;
            }
            let id = value.strip_prefix('"')?.strip_suffix('"')?;
            if id.is_empty() || id.contains('"') {
                return None;
            }
            bundles.push(id.to_owned());
        }
        if (!listing.trim().is_empty() && found == 0) || reports > found {
            return None;
        }
        Some(Self { pids, bundles })
    }

    fn contains(&self, id: &str, pids: &[u32]) -> bool {
        self.bundles
            .iter()
            .any(|host| host.eq_ignore_ascii_case(id))
            || pids.iter().any(|pid| self.pids.contains(pid))
    }
}

/// Whether `fm` may quit or signal `id` (`action` is "quitting" or
/// "signalling"): not when it runs inside that app, as brew's
/// `hosting_brew?`, and not when that cannot be established.
fn can_stop(hosts: &OnceCell<Option<Hosts>>, id: &str, pids: &[u32], action: &str) -> bool {
    let Some(hosts) = hosts.get_or_init(Hosts::read) else {
        ui::warn(&format!(
            "Skipping {action} application '{id}': `ps` or `lsappinfo` could not tell which applications `fm` is running inside. Quit '{id}' yourself, then run the command again."
        ));
        return false;
    };
    if hosts.contains(id, pids) {
        ui::warn(&format!(
            "Skipping {action} application '{id}' as `fm` is running inside it."
        ));
        return false;
    }
    true
}

/// `signal:` values as `(signal, bundle id)` pairs; a flat list is paired up.
pub fn signal_pairs(value: &Value) -> Vec<(String, String)> {
    let list = items(value);
    if list.iter().all(Value::is_string) {
        return list
            .chunks(2)
            .filter_map(|pair| {
                Some((
                    pair.first()?.as_str()?.to_owned(),
                    pair.get(1)?.as_str()?.to_owned(),
                ))
            })
            .collect();
    }
    list.iter()
        .filter_map(|pair| {
            let pair = pair.as_array()?;
            Some((
                pair.first()?.as_str()?.to_owned(),
                pair.get(1)?.as_str()?.to_owned(),
            ))
        })
        .collect()
}

/// PIDs of launchd jobs for a bundle id (`application.<id>.<n>` rows).
fn pids_for(id: &str) -> Result<Vec<u32>> {
    let listed = system::run_checked(&SysCommand::new("/bin/launchctl", &["list"]), false, false)?;
    Ok(launchctl_pids(&listed.stdout, id))
}

pub fn launchctl_pids(listing: &str, id: &str) -> Vec<u32> {
    let pattern = regex::Regex::new(&format!(
        r"^(application\.)?{}(\.\d+){{0,2}}$",
        regex::escape(id)
    ))
    .expect("escaped pattern is valid");
    listing
        .lines()
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let pid = fields
                .next()?
                .trim()
                .parse::<u32>()
                .ok()
                .filter(|pid| *pid != 0)?;
            let label = fields.nth(1)?.trim();
            pattern.is_match(label).then_some(pid)
        })
        .collect()
}

/// Remove the files of every package that matches `pattern`, then forget
/// its receipt, as brew's `Pkg#uninstall` does. The first failed removal
/// stops the batch, so a receipt is never forgotten while its files stay.
fn uninstall_packages(
    pattern: &str,
    mut run: impl FnMut(&SysCommand) -> Result<system::Ran>,
) -> Result<()> {
    let reason = |ran: &system::Ran| match ran.stderr.trim() {
        "" => "it printed no error".to_owned(),
        stderr => stderr.to_owned(),
    };
    // brew ignores the status of the lookup: no match exits 1 with no output.
    let listed = run(&SysCommand::new(
        "/usr/sbin/pkgutil",
        &[&format!("--pkgs={pattern}")],
    ))?;
    if !listed.success && !listed.stderr.trim().is_empty() {
        ui::warn(&format!(
            "could not list the packages that match `{pattern}`: {}",
            reason(&listed)
        ));
    }
    for id in listed
        .stdout
        .lines()
        .map(str::trim)
        .filter(|id| !id.is_empty())
    {
        ui::say(format_args!("{id}"));
        let mut query = |flag: &str| -> Result<String> {
            let ran = run(&SysCommand::new("/usr/sbin/pkgutil", &[flag, id]))?;
            if !ran.success {
                bail!(
                    "`pkgutil {flag} {id}` failed: {}. Nothing was removed and the receipt was kept; check the package with `pkgutil --pkg-info {id}`",
                    reason(&ran)
                );
            }
            Ok(ran.stdout)
        };
        let root = package_root(id, &query("--pkg-info-plist")?)?;
        let mut paths = Vec::new();
        for entry in query("--files")?.lines().filter(|line| !line.is_empty()) {
            paths.push(super::inside(&root, entry).map_err(|_| {
                anyhow!(
                    "the receipt of package {id} lists `{entry}`, which is outside its install location {}. Nothing was removed; check the receipt with `pkgutil --files {id}`",
                    root.display()
                )
            })?);
        }
        for command in package_removal(id, paths) {
            let ran = run(&command)?;
            // rmdir leaves a shared or protected directory in place, as brew's
            // rmdir.sh does; a sudo failure prints lines of its own.
            let kept_directory = command.program == "/bin/rmdir"
                && !ran.stderr.trim().is_empty()
                && ran.stderr.lines().all(|line| line.starts_with("rmdir:"));
            if ran.success || kept_directory {
                continue;
            }
            if command.program == "/usr/sbin/pkgutil" {
                bail!(
                    "removed the files of package {id}, but `pkgutil --forget {id}` failed: {}.\nForget the receipt with `sudo pkgutil --forget {id}`",
                    reason(&ran)
                );
            }
            bail!(
                "could not remove the files of package {id} (`sudo {}` failed: {}), so its receipt was kept.\nFix the cause and run the command again, or forget the receipt by hand with `sudo pkgutil --forget {id}`",
                command.program,
                reason(&ran)
            );
        }
    }
    Ok(())
}

/// `volume` + `install-location` from `pkgutil --pkg-info-plist`. Both must
/// be present, as in brew, and the location must stay inside the volume.
fn package_root(id: &str, plist: &str) -> Result<PathBuf> {
    let field = |key: &str| {
        crate::services::plist_string(plist, key).with_context(|| {
            format!(
                "the receipt of package {id} has no `{key}`, so its files cannot be found. Nothing was removed; check the receipt with `pkgutil --pkg-info {id}`"
            )
        })
    };
    let volume = PathBuf::from(field("volume")?);
    let location = field("install-location")?;
    if !volume.is_absolute()
        || volume
            .components()
            .any(|part| part == std::path::Component::ParentDir)
    {
        bail!(
            "the receipt of package {id} names the volume `{}`, which is not an absolute path. Nothing was removed; check the receipt with `pkgutil --pkg-info {id}`",
            volume.display()
        );
    }
    super::inside(&volume, location.trim_start_matches('/')).map_err(|_| {
        anyhow!(
            "the receipt of package {id} names the install location `{location}`, which leaves its volume. Nothing was removed; check the receipt with `pkgutil --pkg-info {id}`"
        )
    })
}

/// Commands that remove a package's files (files, symlinks and devices
/// first, then directories deepest first) and forget its receipt. As with
/// brew's `file?`/`directory?`, a path the user cannot see is skipped.
fn package_removal(id: &str, paths: Vec<PathBuf>) -> Vec<SysCommand> {
    use std::os::unix::fs::FileTypeExt as _;
    let mut files = Vec::new();
    let mut dirs = Vec::new();
    for path in paths {
        if UNDELETABLE.iter().any(|item| path == Path::new(item)) {
            continue;
        }
        let Ok(kind) = path.symlink_metadata().map(|meta| meta.file_type()) else {
            continue;
        };
        if kind.is_symlink() || kind.is_file() || kind.is_char_device() || kind.is_block_device() {
            files.push(path);
        } else if kind.is_dir() {
            dirs.push(path);
        }
    }
    let mut commands = Vec::new();
    for chunk in files.chunks(256) {
        let mut command = SysCommand::new("/bin/rm", &["-f", "--"]).sudo(true);
        command
            .args
            .extend(chunk.iter().map(|path| path.to_string_lossy().into_owned()));
        commands.push(command);
    }
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
    for chunk in dirs.chunks(256) {
        let mut command = SysCommand::new("/bin/rmdir", &["--"]).sudo(true);
        command
            .args
            .extend(chunk.iter().map(|path| path.to_string_lossy().into_owned()));
        commands.push(command);
    }
    commands.push(SysCommand::new("/usr/sbin/pkgutil", &["--forget", id]).sudo(true));
    commands
}

/// Expand `~` from `HOME`, refuse relative paths and `..`, then glob.
pub fn resolve_paths(env: &Env<'_>, value: &Value) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    for text in strings(value) {
        let path = super::record::expand_tilde(&text, &env.home);
        if !path.is_absolute() {
            bail!(
                "the cask names the relative path `{text}` for removal; only absolute or `~` paths are allowed. Report the cask"
            );
        }
        if path
            .components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
        {
            bail!(
                "the cask names the path `{text}` with `..` for removal, which is not allowed. Report the cask"
            );
        }
        out.extend(super::glob(&path.to_string_lossy()));
    }
    Ok(out)
}

/// Move a path into `~/.Trash`, renaming on a clash.
fn trash(path: &Path, home: &Path) -> Result<()> {
    super::guard(path)?;
    let bin = home.join(".Trash");
    std::fs::create_dir_all(&bin)?;
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "item".to_owned());
    let mut target = bin.join(&name);
    let mut counter = 1;
    while target.symlink_metadata().is_ok() {
        target = bin.join(format!("{name} {counter}"));
        counter += 1;
    }
    std::fs::rename(path, &target)?;
    Ok(())
}

/// Remove `.DS_Store` files and directories that hold only directories.
fn remove_if_empty(dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut empty = true;
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_name() == ".DS_Store" {
            let _ = std::fs::remove_file(&path);
        } else if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            empty &= remove_if_empty(&path);
        } else {
            empty = false;
        }
    }
    empty && std::fs::remove_dir(dir).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn system_command_builders() {
        assert_eq!(
            quit_command("org.mozilla.firefox").args,
            ["-l", "JavaScript", "-e", QUIT_SCRIPT, "org.mozilla.firefox"]
        );
        assert_eq!(
            login_item_command("AlDente").display(),
            "/usr/bin/osascript -e 'tell application \"System Events\" to delete every login item whose name is \"AlDente\"'"
        );
        let commands = launchctl_commands("com.x.helper", true, Path::new("/H"), true).unwrap();
        let shown: Vec<String> = commands.iter().map(SysCommand::display).collect();
        assert_eq!(
            shown,
            [
                "/usr/bin/sudo -u root -E -- /bin/launchctl list com.x.helper",
                "/usr/bin/sudo -u root -E -- /bin/launchctl remove com.x.helper",
                "/usr/bin/sudo -u root -E -- /bin/rm -f -- /Library/LaunchAgents/com.x.helper.plist",
                "/usr/bin/sudo -u root -E -- /bin/rm -f -- /Library/LaunchDaemons/com.x.helper.plist",
            ]
        );
        let user = launchctl_commands("com.x.helper", false, Path::new("/H"), true).unwrap();
        assert_eq!(
            user[2].display(),
            "/bin/rm -f -- /H/Library/LaunchAgents/com.x.helper.plist"
        );
    }

    #[test]
    fn signals_and_pids() {
        assert_eq!(
            signal_pairs(&json!(["QUIT", "com.adobe.accmac"])),
            [("QUIT".to_owned(), "com.adobe.accmac".to_owned())]
        );
        assert_eq!(
            signal_pairs(&json!([["TERM", "a"], ["KILL", "a"]])).len(),
            2
        );
        let listing = "PID\tStatus\tLabel\n123\t0\tapplication.com.x.app.12345.67890\n-\t0\tcom.x.app\n456\t0\tcom.x.app\n789\t0\tcom.x.application2\n";
        assert_eq!(launchctl_pids(listing, "com.x.app"), [123, 456]);
    }

    fn ran(success: bool, stdout: &str, stderr: &str) -> system::Ran {
        system::Ran {
            success,
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }

    /// Files, symlinks (even broken ones) and directories are told apart as
    /// brew does; missing paths and paths the user cannot see are skipped.
    #[test]
    fn hosts_cover_nested_apps_and_signal_targets() {
        let pids = ancestors("90 43\n 43   32\n32 9\n9 1\n99 1\n", 90).unwrap();
        assert_eq!(pids, [90, 43, 32, 9]);
        // `lsappinfo info -only bundleid` output, with a process that has no
        // bundle id (as "Raycast Backend").
        let listing = "[ NULL ]  ASN:0x0-0x1:\n  bundleID=\"org.example.Helper\" \n  bundle path=[ NULL ]\n\n\
            [ NULL ]  ASN:0x0-0xa00a: \n    bundleID=[ NULL ] \n    bundle path=[ NULL ] \n\n\
            [ NULL ]  ASN:0x0-0x2:\n  bundleID=\"org.example.Host\"\n  executable path=[ NULL ]\n";
        let hosts = OnceCell::from(Hosts::from_listing(pids, listing));
        assert!(hosts.get().unwrap().is_some());
        assert!(!can_stop(&hosts, "org.example.host", &[], "quitting"));
        assert!(!can_stop(&hosts, "org.example.Helper", &[99], "signalling"));
        assert!(!can_stop(
            &hosts,
            "org.example.other",
            &[99, 32],
            "signalling"
        ));
        assert!(can_stop(
            &hosts,
            "org.example.HostExtra",
            &[99],
            "signalling"
        ));
    }

    #[test]
    fn unknown_processes_are_not_interrupted() {
        assert!(ancestors("90 43\n43 90", 90).is_none());
        assert!(ancestors("90 43", 90).is_none());
        assert!(ancestors("90 0", 90).is_none());
        assert!(Hosts::from_listing(vec![90], "").is_some()); // No GUI ancestors.
        assert!(Hosts::from_listing(vec![90], "unexpected output").is_none());
        assert!(Hosts::from_listing(vec![90], "bundleID=\"\"").is_none());
        assert!(
            Hosts::from_listing(
                vec![90],
                "A ASN:1\nbundleID=\"org.example.Helper\"\nB ASN:2"
            )
            .is_none()
        );
        assert!(!can_stop(
            &OnceCell::from(None),
            "org.example.App",
            &[],
            "quitting"
        ));
    }

    #[test]
    fn package_removal_order() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("X.app/Contents")).unwrap();
        std::fs::write(root.join("X.app/Contents/Info.plist"), b"x").unwrap();
        std::os::unix::fs::symlink("missing", root.join("X.app/link")).unwrap();
        std::fs::create_dir(root.join("locked")).unwrap();
        std::fs::write(root.join("locked/secret"), b"x").unwrap();
        std::fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o000))
            .unwrap();
        let entries = [
            "X.app",
            "X.app/Contents",
            "X.app/Contents/Info.plist",
            "X.app/link",
            "X.app/gone",
            "locked",
            "locked/secret",
        ];
        let commands = package_removal(
            "com.x.pkg",
            entries.iter().map(|entry| root.join(entry)).collect(),
        );
        std::fs::set_permissions(root.join("locked"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let shown: Vec<String> = commands
            .iter()
            .map(|command| format!("{} {}", command.program, command.args.join(" ")))
            .collect();
        let at = |entry: &str| root.join(entry).display().to_string();
        assert_eq!(
            shown,
            [
                format!(
                    "/bin/rm -f -- {} {}",
                    at("X.app/Contents/Info.plist"),
                    at("X.app/link")
                ),
                format!(
                    "/bin/rmdir -- {} {} {}",
                    at("X.app/Contents"),
                    at("X.app"),
                    at("locked")
                ),
                "/usr/sbin/pkgutil --forget com.x.pkg".to_owned(),
            ]
        );
        assert!(commands.iter().all(|command| command.sudo));
    }

    /// Each step of a package uninstall, and what a failure there does.
    #[test]
    fn package_uninstall_stops_before_forgetting() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("Tools & Extras");
        std::fs::create_dir_all(root.join("Sub")).unwrap();
        std::fs::write(root.join("App Data\tFile"), b"").unwrap();
        let info = format!(
            "<dict><key>volume</key>\n\t<string>{}</string>\n\
             <key>install-location</key>\n\t<string>Tools &amp; Extras</string></dict>",
            dir.path().display()
        );
        let steps = [
            "--pkgs=example",
            "--pkg-info-plist",
            "--files",
            "/bin/rm",
            "/bin/rmdir",
            "--forget",
        ];
        let simulate = |fail_at: usize, stderr: &str| {
            let mut count = 0;
            let result = uninstall_packages("example", |command| {
                let step = if command.program == "/usr/sbin/pkgutil" {
                    command.args[0].as_str()
                } else {
                    command.program.as_str()
                };
                assert_eq!(step, steps[count]);
                let ok = count != fail_at;
                let stdout = match step {
                    _ if !ok => "",
                    "--pkgs=example" => "org.example.pkg\n",
                    "--pkg-info-plist" => info.as_str(),
                    "--files" => "App Data\tFile\nSub\n",
                    _ => "",
                };
                if command.program == "/bin/rm" {
                    assert_eq!(Path::new(&command.args[2]), root.join("App Data\tFile"));
                }
                count += 1;
                Ok(ran(ok, stdout, if ok { "" } else { stderr }))
            });
            (result.map_err(|error| error.to_string()), count)
        };
        let (result, count) = simulate(usize::MAX, "");
        assert_eq!((result, count), (Ok(()), steps.len()));
        // A failed lookup lists nothing and is not an error, as in brew.
        let (result, count) = simulate(0, "");
        assert_eq!((result, count), (Ok(()), 1));
        for (fail_at, stderr, expected) in [
            (
                1,
                "",
                "it printed no error. Nothing was removed and the receipt was kept",
            ),
            (
                2,
                "bad",
                "`pkgutil --files org.example.pkg` failed: bad. Nothing was removed",
            ),
            (
                3,
                "rm: denied",
                "`sudo /bin/rm` failed: rm: denied), so its receipt was kept",
            ),
            (
                4,
                "sudo: a password is required",
                "`sudo /bin/rmdir` failed",
            ),
            (4, "rmdir: x: busy\nsudo: failed", "its receipt was kept"),
            (
                5,
                "no",
                "`pkgutil --forget org.example.pkg` failed: no.\nForget the receipt",
            ),
        ] {
            let (result, count) = simulate(fail_at, stderr);
            let error = result.unwrap_err();
            assert!(error.contains(expected), "{error}");
            assert_eq!(count, fail_at + 1, "{error}");
        }
        // rmdir keeps a shared directory in place; the receipt is forgotten.
        let (result, count) = simulate(4, "rmdir: Sub: Directory not empty\n");
        assert_eq!((result, count), (Ok(()), steps.len()));
    }

    #[test]
    fn invalid_package_receipts_abort_before_any_removal() {
        let info =
            "<key>volume</key><string>/</string><key>install-location</key><string>Apps</string>";
        for (plist, files, expected) in [
            ("", "item", "has no `volume`"),
            (
                "<key>volume</key><string>/</string>",
                "item",
                "has no `install-location`",
            ),
            (
                "<key>volume</key><string>v</string><key>install-location</key><string>x</string>",
                "item",
                "names the volume `v`, which is not an absolute path",
            ),
            (
                "<key>volume</key><string>/</string><key>install-location</key><string>a/../..</string>",
                "item",
                "names the install location `a/../..`, which leaves its volume",
            ),
            (info, "item\n../other", "lists `../other`, which is outside"),
            (info, "/other", "lists `/other`, which is outside"),
        ] {
            let error = uninstall_packages("example", |command| {
                assert!(!command.sudo, "{}", command.display());
                let stdout = match command.args[0].as_str() {
                    "--pkgs=example" => "org.example.pkg",
                    "--pkg-info-plist" => plist,
                    "--files" => files,
                    arg => panic!("unexpected command argument {arg}"),
                };
                Ok(ran(true, stdout, ""))
            })
            .unwrap_err()
            .to_string();
            assert!(error.contains(expected), "{error}");
            assert!(error.contains("Nothing was removed"), "{error}");
        }
    }

    #[test]
    fn trash_and_rmdir_stay_in_home() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap();
        std::fs::create_dir_all(home.join(".config/op")).unwrap();
        std::fs::write(home.join(".config/op/config"), b"x").unwrap();
        trash(&home.join(".config/op"), &home).unwrap();
        assert!(home.join(".Trash/op/config").is_file());
        std::fs::create_dir_all(home.join(".config/op")).unwrap();
        trash(&home.join(".config/op"), &home).unwrap();
        assert!(home.join(".Trash/op 1").is_dir());
        std::fs::create_dir_all(home.join("a/b/c")).unwrap();
        std::fs::write(home.join("a/b/.DS_Store"), b"").unwrap();
        assert!(remove_if_empty(&home.join("a")));
        assert!(!home.join("a").exists());
        assert!(undeletable(&home.join("Library"), &home));
        assert!(trash(Path::new("/Users/nobody/x"), Path::new("/Users/nobody")).is_err());
    }
}
