//! Linking tap shell completions and manual pages into the prefix, and the
//! `homebrew.linkcompletions` setting (brew's `Homebrew::Completions` and
//! `Utils::Link`).

use crate::config::Paths;
use crate::tap::TapName;
use anyhow::{Context as _, Result};
use std::path::{Path, PathBuf};

/// `(tap subdirectory, prefix directory)` for each shell.
const COMPLETIONS: [(&str, &str); 3] = [
    ("completions/bash", "etc/bash_completion.d"),
    ("completions/zsh", "share/zsh/site-functions"),
    ("completions/fish", "share/fish/vendor_completions.d"),
];

/// brew's `Settings.read`: `homebrew.<key>` in the repository's git config.
/// Without a git repository (a ferment-only prefix) the settings live in
/// `<prefix>/var/homebrew/settings`, one `key=value` per line.
pub fn setting(paths: &Paths, key: &str) -> Option<String> {
    if paths.repository.join(".git/config").exists() {
        return crate::git::config_get(&paths.repository, &format!("homebrew.{key}"))
            .filter(|value| !value.is_empty());
    }
    let text = std::fs::read_to_string(settings_file(paths)).ok()?;
    text.lines()
        .find_map(|line| line.strip_prefix(&format!("{key}=")))
        .map(str::to_owned)
}

fn settings_file(paths: &Paths) -> PathBuf {
    paths.prefix.join("var/homebrew/settings")
}

/// brew's `Settings.write`.
pub fn set_setting(paths: &Paths, key: &str, value: &str) -> Result<()> {
    if setting(paths, key).as_deref() == Some(value) {
        return Ok(());
    }
    if paths.repository.join(".git/config").exists() {
        return crate::git::config_set(&paths.repository, &format!("homebrew.{key}"), value);
    }
    let file = settings_file(paths);
    let mut lines: Vec<String> = std::fs::read_to_string(&file)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.starts_with(&format!("{key}=")))
        .map(str::to_owned)
        .collect();
    lines.push(format!("{key}={value}"));
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::store::write_atomic(&file, (lines.join("\n") + "\n").as_bytes())
}

/// Whether external tap completions are linked (`fm completions link`).
pub fn linked(paths: &Paths) -> bool {
    setting(paths, "linkcompletions").as_deref() == Some("true")
}

/// Files under `dir`, recursively.
fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(current) = stack.pop() {
        for entry in std::fs::read_dir(&current).into_iter().flatten().flatten() {
            let path = entry.path();
            // Not `is_dir`: a symlink to `..` in a tap would loop forever.
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                stack.push(path);
            } else {
                out.push(path);
            }
        }
    }
    out
}

/// brew's `link_src_dst_dirs`: a relative symlink in `dst_dir` for every
/// file of `src_dir`; existing files that are not our links are left and
/// reported.
fn link_dir(src_dir: &Path, dst_dir: &Path, command: &str) -> Result<()> {
    let mut conflicts = Vec::new();
    for src in files(src_dir) {
        let Ok(relative) = src.strip_prefix(src_dir) else {
            continue;
        };
        let dst = dst_dir.join(relative);
        if dst.is_symlink() {
            if std::fs::canonicalize(&dst).ok() == std::fs::canonicalize(&src).ok() {
                continue;
            }
            std::fs::remove_file(&dst)?;
        }
        if dst.exists() {
            conflicts.push(dst);
            continue;
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let parent = dst.parent().unwrap_or(dst_dir);
        std::os::unix::fs::symlink(crate::link::relative_path(parent, &src), &dst)
            .with_context(|| format!("link {}", dst.display()))?;
    }
    if !conflicts.is_empty() {
        let shown: Vec<String> = conflicts
            .iter()
            .map(|path| format!("  {}", path.display()))
            .collect();
        crate::ui::warn(&format!(
            "Could not link:\n{}\nPlease delete these paths and run:\n  {command}",
            shown.join("\n")
        ));
    }
    Ok(())
}

/// brew's `unlink_src_dst_dirs`.
fn unlink_dir(src_dir: &Path, dst_dir: &Path) {
    for src in files(src_dir) {
        let Ok(relative) = src.strip_prefix(src_dir) else {
            continue;
        };
        let dst = dst_dir.join(relative);
        if dst.is_symlink() && std::fs::canonicalize(&dst).ok() == std::fs::canonicalize(&src).ok()
        {
            let _ = std::fs::remove_file(&dst);
        }
        if let Some(parent) = dst.parent() {
            let _ = std::fs::remove_dir(parent);
        }
    }
}

fn link_tap_completions(paths: &Paths, tap_dir: &Path, command: &str) -> Result<()> {
    for (src, dst) in COMPLETIONS {
        link_dir(&tap_dir.join(src), &paths.prefix.join(dst), command)?;
    }
    Ok(())
}

fn unlink_tap_completions(paths: &Paths, tap_dir: &Path) {
    for (src, dst) in COMPLETIONS {
        unlink_dir(&tap_dir.join(src), &paths.prefix.join(dst));
    }
}

/// brew's `Tap#link_completions_and_manpages`, run after tapping: manual
/// pages always, completions when linking is on (official taps always).
pub fn link_tap(paths: &Paths, tap: &TapName, quiet: bool) -> Result<()> {
    let dir = tap.path(paths);
    let command = "fm tap --repair";
    link_dir(
        &dir.join("manpages"),
        &paths.prefix.join("share/man/man1"),
        command,
    )?;
    if !quiet {
        show_message_if_needed(paths)?;
    }
    if tap.is_official() || linked(paths) {
        link_tap_completions(paths, &dir, command)
    } else {
        unlink_tap_completions(paths, &dir);
        Ok(())
    }
}

/// Undo [`link_tap`] before a tap is removed.
pub fn unlink_tap(paths: &Paths, tap: &TapName) {
    let dir = tap.path(paths);
    unlink_dir(&dir.join("manpages"), &paths.prefix.join("share/man/man1"));
    unlink_tap_completions(paths, &dir);
}

/// `completions link`.
pub fn link_all(paths: &Paths) -> Result<()> {
    set_setting(paths, "linkcompletions", "true")?;
    for tap in crate::tap::installed_taps(paths) {
        link_tap_completions(paths, &tap.path(paths), "fm completions link")?;
    }
    Ok(())
}

/// `completions unlink`.
pub fn unlink_all(paths: &Paths) -> Result<()> {
    set_setting(paths, "linkcompletions", "false")?;
    for tap in crate::tap::installed_taps(paths) {
        if !tap.is_official() {
            unlink_tap_completions(paths, &tap.path(paths));
        }
    }
    Ok(())
}

/// brew's one-time notice when a tap ships completions that are not linked.
fn show_message_if_needed(paths: &Paths) -> Result<()> {
    if setting(paths, "completionsmessageshown").as_deref() == Some("true") {
        return Ok(());
    }
    let any = crate::tap::installed_taps(paths).iter().any(|tap| {
        !tap.is_official()
            && ["bash", "zsh", "fish"]
                .iter()
                .any(|shell| tap.path(paths).join("completions").join(shell).exists())
    });
    if !any {
        return Ok(());
    }
    crate::ui::ohai("Homebrew completions for external commands are unlinked by default.");
    crate::ui::say(format_args!(
        "To opt-in to automatically linking external tap shell completion files, run:\n  fm completions link\nThen, follow the directions at https://docs.brew.sh/Shell-Completion"
    ));
    set_setting(paths, "completionsmessageshown", "true")
}
