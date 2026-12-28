//! Declarative `preflight_steps`, `postflight_steps`,
//! `uninstall_preflight_steps` and `uninstall_postflight_steps`.
//!
//! Each step is `{"type": ..., fields}` with path specs `{"path", "base"}`
//! and `{{token}}` templates. Steps are skipped unless every guard matches.
//! Steps that need root or run programs go through [`super::system`].

use super::artifacts::Env;
use super::record::Artifact;
use super::system::{self, SysCommand};
use crate::ui;
use anyhow::{Context as _, Result, bail};
use serde_json::Value;
use std::path::{Path, PathBuf};

/// Expand `{{token}}` templates; unknown tokens stay as they are.
pub fn expand(env: &Env<'_>, text: &str) -> String {
    if !text.contains("{{") {
        return text.to_owned();
    }
    let version =
        crate::version::Version::new(env.version.split(',').next().unwrap_or(env.version));
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find("{{") {
        out.push_str(&rest[..start]);
        let Some(end) = rest[start..].find("}}") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let name = &rest[start + 2..start + end];
        let prefix = &env.paths.prefix;
        let value = match name {
            "HOMEBREW_PREFIX" | "homebrew_prefix" => Some(prefix.to_string_lossy().into_owned()),
            "HOMEBREW_CELLAR" => Some(env.paths.cellar.to_string_lossy().into_owned()),
            // ferment stands in for brew in templates and child environments.
            "HOMEBREW_BREW_FILE" => Some(
                std::env::current_exe()
                    .unwrap_or_else(|_| prefix.join("bin/fm"))
                    .to_string_lossy()
                    .into_owned(),
            ),
            "token" | "name" => Some(env.token.to_owned()),
            "arch" => Some(
                if cfg!(target_arch = "aarch64") {
                    "arm64"
                } else {
                    "x86_64"
                }
                .to_owned(),
            ),
            "user" => Some(std::env::var("USER").unwrap_or_default()),
            "version" => Some(env.version.to_owned()),
            "version.major" => Some(version.major()),
            "version.major_minor" => Some(version.major_minor()),
            "staged_path" => Some(env.staged.to_string_lossy().into_owned()),
            "caskroom_path" => Some(
                env.paths
                    .caskroom
                    .join(env.token)
                    .to_string_lossy()
                    .into_owned(),
            ),
            "temp" => Some(env.temp.to_string_lossy().into_owned()),
            "home" => Some(env.home.to_string_lossy().into_owned()),
            "bash_completion" => Some(
                prefix
                    .join("etc/bash_completion.d")
                    .to_string_lossy()
                    .into_owned(),
            ),
            "zsh_completion" => Some(
                prefix
                    .join("share/zsh/site-functions")
                    .to_string_lossy()
                    .into_owned(),
            ),
            "fish_completion" => Some(
                prefix
                    .join("share/fish/vendor_completions.d")
                    .to_string_lossy()
                    .into_owned(),
            ),
            other if super::DIRS.iter().any(|(key, _)| *key == other) => {
                Some(env.config.dir(other).to_string_lossy().into_owned())
            }
            _ => None,
        };
        match value {
            Some(value) => out.push_str(&value),
            None => out.push_str(&rest[start..start + end + 2]),
        }
        rest = &rest[start + end + 2..];
    }
    out.push_str(rest);
    out
}

/// Resolve a path spec (`{"path", "base"}` or a plain string).
pub fn path(env: &Env<'_>, spec: &Value) -> Result<PathBuf> {
    let resolved = resolve(env, spec)?;
    // Step data comes from the API and from tap Ruby files: like the
    // `delete` directive, a step may not climb out with `..`.
    if resolved
        .components()
        .any(|part| part == std::path::Component::ParentDir)
    {
        bail!(
            "the cask step path {} contains `..`, which ferment refuses. Report the cask",
            resolved.display()
        );
    }
    Ok(resolved)
}

fn resolve(env: &Env<'_>, spec: &Value) -> Result<PathBuf> {
    let (text, base) = match spec {
        Value::String(text) => (text.as_str(), None),
        Value::Object(map) => (
            map.get("path").and_then(Value::as_str).unwrap_or(""),
            map.get("base").and_then(Value::as_str),
        ),
        _ => bail!("a step path is malformed. Report the cask"),
    };
    let text = expand(env, text);
    let root = match base {
        None | Some("absolute") => return Ok(super::record::expand_tilde(&text, &env.home)),
        Some("relative") => return Ok(PathBuf::from(text)),
        Some("home") => env.home.clone(),
        Some("temp") => env.temp.clone(),
        Some("homebrew_prefix") => env.paths.prefix.clone(),
        Some("staged_path") => env.staged.clone(),
        Some("caskroom_path") => env.paths.caskroom.join(env.token),
        Some("search_path") => {
            let found = std::env::var("PATH")
                .unwrap_or_default()
                .split(':')
                .map(|dir| Path::new(dir).join(&text))
                .find(|candidate| candidate.exists());
            return Ok(found.unwrap_or_else(|| PathBuf::from(&text)));
        }
        Some(key) if super::DIRS.iter().any(|(name, _)| *name == key) => env.config.dir(key),
        Some(other) => bail!(
            "the step path base `{other}` is not supported by this version of ferment. Update with `fm self-update` and try again"
        ),
    };
    Ok(if text.is_empty() {
        root
    } else {
        root.join(text.trim_start_matches('/'))
    })
}

/// A path spec expanded with globs.
fn paths(env: &Env<'_>, spec: &Value) -> Result<Vec<PathBuf>> {
    let path = path(env, spec)?;
    let text = path.to_string_lossy();
    Ok(if text.contains(['*', '?', '[', '{']) {
        super::glob(&text)
    } else {
        vec![path]
    })
}

fn guard_matches(env: &Env<'_>, guard: &Value) -> Result<bool> {
    Ok(match guard.get("condition").and_then(Value::as_str) {
        Some("if_exists") => !paths(env, guard)?
            .iter()
            .all(|path| path.symlink_metadata().is_err()),
        Some("unless_exists") => paths(env, guard)?
            .iter()
            .all(|path| path.symlink_metadata().is_err()),
        Some("on") => {
            guard.get("value").and_then(Value::as_str)
                == Some(if cfg!(target_os = "macos") {
                    "macos"
                } else {
                    "linux"
                })
        }
        _ => true,
    })
}

fn flag(step: &Value, key: &str) -> bool {
    step.get(key).and_then(Value::as_bool).unwrap_or(false)
}

fn wants_sudo(step: &Value, target: &Path) -> bool {
    match step.get("sudo") {
        Some(Value::Bool(sudo)) => *sudo,
        Some(Value::String(mode)) if mode == "if_needed" => {
            // Root is needed when the nearest existing parent is not writable.
            let parent = target
                .ancestors()
                .skip(1)
                .find(|dir| dir.is_dir())
                .unwrap_or(Path::new("/"));
            tempfile::tempfile_in(parent).is_err()
        }
        _ => false,
    }
}

fn strings(value: Option<&Value>) -> Vec<String> {
    match value {
        Some(Value::String(one)) => vec![one.clone()],
        Some(Value::Array(list)) => list
            .iter()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect(),
        _ => Vec::new(),
    }
}

/// Run every step of a `*_steps` stanza whose guards match.
pub fn run(env: &Env<'_>, artifact: &Artifact) -> Result<()> {
    for step in artifact.steps() {
        let guards = step
            .get("guards")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut skip = false;
        for guard in guards {
            if !guard_matches(env, guard)? {
                skip = true;
                break;
            }
        }
        if skip {
            continue;
        }
        if env.options.dry_run {
            crate::ui::say(format_args!(
                "Would run the {} step: {}",
                step.get("type").and_then(Value::as_str).unwrap_or("?"),
                step
            ));
            continue;
        }
        run_step(env, step).with_context(|| {
            format!(
                "run the {} step of {}",
                step.get("type").and_then(Value::as_str).unwrap_or("?"),
                artifact.key
            )
        })?;
    }
    Ok(())
}

/// The uninstall phase of pre/postflight steps: remove `symlink` steps
/// marked `uninstall: true`.
pub fn undo_symlinks(env: &Env<'_>, artifact: &Artifact) -> Result<()> {
    for step in artifact.steps() {
        if step.get("type").and_then(Value::as_str) != Some("symlink") || !flag(step, "uninstall") {
            continue;
        }
        let target = path(env, step.get("target").unwrap_or(&Value::Null))?;
        if !target.is_symlink() {
            continue;
        }
        if env.options.dry_run {
            crate::ui::say(format_args!(
                "Would remove the symlink {}",
                target.display()
            ));
        } else if wants_sudo(step, &target) {
            system::run_checked(
                &SysCommand::new("/bin/rm", &["-f", "--"])
                    .arg(target.to_string_lossy())
                    .sudo(true),
                false,
                false,
            )?;
        } else {
            super::guard(&target)?;
            std::fs::remove_file(&target)
                .with_context(|| format!("remove {}", target.display()))?;
        }
    }
    Ok(())
}

fn run_step(env: &Env<'_>, step: &Value) -> Result<()> {
    let kind = step.get("type").and_then(Value::as_str).unwrap_or_default();
    let get = |key: &str| step.get(key).unwrap_or(&Value::Null);
    match kind {
        "mkdir_p" | "mkdir" => {
            let dir = path(env, get("path"))?;
            super::guard(&dir)?;
            std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        }
        "touch" => {
            let file = path(env, get("path"))?;
            super::guard(&file)?;
            if let Some(parent) = file.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(&file)
                .with_context(|| format!("touch {}", file.display()))?;
        }
        "move" | "copy" => {
            let sources = paths(env, get("source"))?;
            let target = path(env, get("target"))?;
            super::guard(&target)?;
            for source in sources {
                let dest = if target.is_dir() {
                    target.join(source.file_name().unwrap_or_default())
                } else {
                    target.clone()
                };
                if dest.symlink_metadata().is_ok() {
                    if super::directives::undeletable(&dest, &env.home) {
                        bail!(
                            "the cask step would replace {}, which ferment never removes. Report the cask",
                            dest.display()
                        );
                    }
                    let overwrite = step
                        .get("overwrite")
                        .and_then(Value::as_bool)
                        .unwrap_or(kind == "copy");
                    if !overwrite && step.get("overwrite").is_some() {
                        bail!(
                            "{} already exists and the step does not overwrite it",
                            dest.display()
                        );
                    }
                    crate::install::make_writable_and_remove(&dest)
                        .or_else(|_| std::fs::remove_file(&dest))?;
                }
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let status = if kind == "move" {
                    std::process::Command::new("/bin/mv")
                        .arg(&source)
                        .arg(&dest)
                        .status()
                } else {
                    std::process::Command::new("/bin/cp")
                        .arg("-pR")
                        .arg(&source)
                        .arg(&dest)
                        .status()
                };
                if !status.is_ok_and(|status| status.success()) {
                    bail!(
                        "could not {kind} {} to {}",
                        source.display(),
                        dest.display()
                    );
                }
            }
        }
        "move_contents" | "move_children" => {
            let source = path(env, get("source"))?;
            let target = path(env, get("target"))?;
            super::guard(&target)?;
            std::fs::create_dir_all(&target)?;
            for entry in std::fs::read_dir(&source)
                .with_context(|| format!("read {}", source.display()))?
                .flatten()
            {
                if entry.path() == target {
                    continue;
                }
                std::fs::rename(entry.path(), target.join(entry.file_name()))
                    .with_context(|| format!("move {}", entry.path().display()))?;
            }
        }
        "remove" => {
            let list = match get("paths") {
                Value::Array(list) => list.clone(),
                Value::Null => vec![get("path").clone()],
                other => vec![other.clone()],
            };
            let contains = step.get("symlink_target_contains").and_then(Value::as_str);
            let content = step.get("content_contains").and_then(Value::as_str);
            for spec in &list {
                for found in paths(env, spec)? {
                    if let Some(needle) = contains
                        && !std::fs::read_link(&found)
                            .is_ok_and(|link| link.to_string_lossy().contains(needle))
                    {
                        continue;
                    }
                    if let Some(needle) = content
                        && !std::fs::read(&found).is_ok_and(|bytes| {
                            bytes
                                .windows(needle.len().max(1))
                                .any(|window| window == needle.as_bytes())
                        })
                    {
                        continue;
                    }
                    if super::directives::undeletable(&found, &env.home) {
                        crate::ui::warn(&format!(
                            "the cask step would remove {}, which ferment never removes; skipping it",
                            found.display()
                        ));
                    } else if wants_sudo(step, &found) {
                        let flags = if flag(step, "recursive") { "-rf" } else { "-f" };
                        system::run_checked(
                            &SysCommand::new("/bin/rm", &[flags, "--"])
                                .arg(found.to_string_lossy())
                                .sudo(true),
                            false,
                            false,
                        )?;
                    } else if found.symlink_metadata().is_ok() {
                        super::guard(&found)?;
                        if found.is_dir() && !found.is_symlink() {
                            crate::install::make_writable_and_remove(&found)?;
                        } else {
                            std::fs::remove_file(&found)?;
                        }
                    }
                }
            }
        }
        "symlink" => {
            let source = path(env, get("source"))?;
            let target = path(env, get("target"))?;
            if wants_sudo(step, &target) {
                let mut command = SysCommand::new("/bin/ln", &["-s"]);
                if flag(step, "force") {
                    command = command.arg("-f");
                }
                system::run_checked(
                    &command
                        .arg(source.to_string_lossy())
                        .arg(target.to_string_lossy())
                        .sudo(true),
                    false,
                    false,
                )?;
            } else {
                super::guard(&target)?;
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                if flag(step, "force") {
                    let _ = std::fs::remove_file(&target);
                }
                std::os::unix::fs::symlink(&source, &target).with_context(|| {
                    format!("link {} to {}", target.display(), source.display())
                })?;
            }
        }
        "write" => {
            let file = path(env, get("path"))?;
            super::guard(&file)?;
            if flag(step, "overwrite") || file.symlink_metadata().is_err() {
                let content = expand(env, get("content").as_str().unwrap_or_default());
                crate::store::write_atomic(&file, content.as_bytes())?;
            }
        }
        "inreplace" => {
            let file = path(env, get("path"))?;
            super::guard(&file)?;
            let text = std::fs::read_to_string(&file)
                .with_context(|| format!("read {}", file.display()))?;
            let before = expand(env, get("before").as_str().unwrap_or_default());
            let after = expand(env, get("after").as_str().unwrap_or_default());
            let replaced = if flag(step, "regexp") {
                let options = get("regexp_options").as_i64().unwrap_or(0);
                let pattern = ferment_rb::ruby_regex(&before, options).map_err(|what| {
                    anyhow::anyhow!(
                        "the inreplace pattern /{before}/ uses {what}, which ferment cannot run"
                    )
                })?;
                ferment_rb::ruby_replace(&pattern, &text, &after, flag(step, "first_only"))
            } else if flag(step, "first_only") {
                text.replacen(&before, &after, 1)
            } else {
                text.replace(&before, &after)
            };
            if replaced == text && !flag(step, "skip_audit") {
                bail!("inreplace found nothing to replace in {}", file.display());
            }
            std::fs::write(&file, replaced)?;
        }
        "set_permissions" => {
            let mode = get("permissions").as_str().unwrap_or("0644").to_owned();
            let mut command = SysCommand::new("/bin/chmod", &[]);
            if !flag(step, "non_recursive") {
                command = command.arg("-R");
            }
            command = command.arg("--").arg(mode);
            let mut any = false;
            for spec in step
                .get("paths")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                for found in paths(env, &spec)?
                    .into_iter()
                    .filter(|found| found.exists())
                {
                    super::guard(&found)?;
                    command = command.arg(found.to_string_lossy());
                    any = true;
                }
            }
            if any {
                let status = std::process::Command::new(&command.program)
                    .args(&command.args)
                    .status()
                    .context("start chmod")?;
                if !status.success() {
                    bail!("chmod failed: {}", command.display());
                }
            }
        }
        "set_ownership" => {
            ui::ohai(&format!(
                "Changing ownership of paths required by {}...",
                env.token
            ));
            let user = step
                .get("user")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .unwrap_or_else(|| std::env::var("USER").unwrap_or_default());
            let group = step.get("group").and_then(Value::as_str).unwrap_or("staff");
            // Linux keeps chown in /usr/bin or /bin, never /usr/sbin.
            let chown = if cfg!(target_os = "macos") {
                "/usr/sbin/chown"
            } else {
                "chown"
            };
            let mut command = SysCommand::new(chown, &[]).sudo(true);
            if !flag(step, "non_recursive") {
                command = command.arg("-R");
            }
            command = command.arg("--").arg(format!("{user}:{group}"));
            for spec in step
                .get("paths")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default()
            {
                for found in paths(env, &spec)?
                    .into_iter()
                    .filter(|found| found.exists())
                {
                    command = command.arg(found.to_string_lossy());
                }
            }
            system::run_checked(&command, false, false)?;
        }
        "run" => {
            let program = match step.get("command") {
                Some(Value::String(name)) => PathBuf::from(expand(env, name)),
                Some(spec) => path(env, spec)?,
                None => bail!("the run step has no command. Report the cask"),
            };
            if !env.options.run_scripts {
                ui::warn(&format!(
                    "Skipping `{}`: FERMENT_CASK_NO_SCRIPTS is set",
                    program.display()
                ));
                return Ok(());
            }
            let mut command = SysCommand::new(&program.to_string_lossy(), &[]);
            command
                .args
                .extend(strings(step.get("args")).iter().map(|arg| expand(env, arg)));
            command.sudo = flag(step, "sudo");
            if let Some(vars) = step.get("env").and_then(Value::as_object) {
                command.env.extend(vars.iter().map(|(key, value)| {
                    (key.clone(), expand(env, value.as_str().unwrap_or_default()))
                }));
            }
            let ran = system::run(&command, false, flag(step, "print_stdout"))?;
            if !ran.success && !flag(step, "allow_failure") {
                bail!("`{}` failed: {}", command.display(), ran.stderr.trim());
            }
            if ran.success
                && let Some(out) = step.get("stdout_path")
            {
                let out = path(env, out)?;
                super::guard(&out)?;
                std::fs::write(&out, ran.stdout)?;
            }
        }
        "terminate_process" => {
            for notice in strings(step.get("notices")) {
                ui::ohai(&notice);
            }
            let name = get("name").as_str().unwrap_or_default().to_owned();
            let full = step.get("match").and_then(Value::as_str) == Some("full");
            let attempts = step
                .get("attempts")
                .and_then(Value::as_u64)
                .unwrap_or(1)
                .max(1);
            let mut done = false;
            for attempt in 0..attempts {
                if attempt > 0 {
                    std::thread::sleep(std::time::Duration::from_secs(1));
                }
                let Some(command) = terminate_command(&name, full, flag(step, "sudo"))? else {
                    continue;
                };
                if system::run(&command, false, false)?.success {
                    done = true;
                    break;
                }
            }
            if !done {
                if let Some(message) = step.get("failure_message").and_then(Value::as_str) {
                    ui::warn(message);
                }
                if flag(step, "must_succeed") {
                    bail!("could not stop {name}. Quit it yourself and run the command again");
                }
            }
        }
        // The user may have trusted it, and the new version needs it.
        "delete_keychain_certificate" if env.upgrading && !env.options.zap => {}
        "delete_keychain_certificate" => {
            let name = get("name").as_str().unwrap_or_default();
            let found = system::run(
                &SysCommand::new(
                    "/usr/bin/security",
                    &["find-certificate", "-a", "-c", name, "-Z"],
                )
                .sudo(true),
                false,
                false,
            )?;
            for line in found.stdout.lines() {
                if let Some(hash) = line.strip_prefix("SHA-1 hash: ") {
                    system::run(
                        &SysCommand::new(
                            "/usr/bin/security",
                            &["delete-certificate", "-Z", hash.trim()],
                        )
                        .sudo(true),
                        false,
                        false,
                    )?;
                }
            }
        }
        "warn" => ui::warn(&expand(env, get("message").as_str().unwrap_or_default())),
        other => ui::warn(&format!(
            "{}: ferment does not support the `{other}` step yet; skipping it. Update with `fm self-update` and run `fm reinstall --cask {}` if the cask misbehaves",
            env.token, env.token
        )),
    }
    Ok(())
}

/// `killall <name>` or `pkill -f <name>`. Linux need not have either
/// (psmisc and procps are optional), so there the processes are found in
/// /proc and signalled with the shell's built-in `kill`; `None` when no
/// process matches.
pub fn terminate_command(name: &str, full: bool, sudo: bool) -> Result<Option<SysCommand>> {
    let command = if cfg!(target_os = "macos") {
        if full {
            SysCommand::new("/usr/bin/pkill", &["-f", name])
        } else {
            SysCommand::new("/usr/bin/killall", &[name])
        }
    } else {
        let pids: Vec<String> = crate::process::matching_pids(name, full)?
            .iter()
            .map(i32::to_string)
            .collect();
        if pids.is_empty() {
            return Ok(None);
        }
        let mut args = vec!["-c", "kill -TERM \"$@\"", "sh"];
        args.extend(pids.iter().map(String::as_str));
        SysCommand::new("/bin/sh", &args)
    };
    Ok(Some(command.sudo(sudo)))
}

#[cfg(test)]
mod tests {
    use super::super::{CaskConfig, CaskOptions};
    use super::*;
    use serde_json::json;

    #[test]
    fn templates_paths_guards_and_file_steps() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let platform = crate::config::Platform::detect();
        let paths = crate::config::Paths::resolve(&platform, |name| {
            (name == "FERMENT_PREFIX").then(|| root.join("prefix"))
        });
        let mut config = CaskConfig::defaults(&root.join("home"));
        config.explicit.insert(
            "appdir".into(),
            root.join("Apps").to_string_lossy().into_owned().into(),
        );
        let options = CaskOptions::default();
        let staged = paths.caskroom.join("demo/2.5.1,99");
        std::fs::create_dir_all(&staged).unwrap();
        let env = Env {
            paths: &paths,
            token: "demo",
            version: "2.5.1,99",
            staged: staged.clone(),
            config: &config,
            options: &options,
            home: root.join("home"),
            auto_updates: false,
            temp: root.join("tmp"),
            skip_missing: false,
            upgrading: false,
        };
        assert_eq!(
            expand(
                &env,
                "{{appdir}}/X.app {{version.major_minor}} {{token}} {{nope}}"
            ),
            format!(
                "{}/X.app 2.5 demo {{{{nope}}}}",
                root.join("Apps").display()
            )
        );
        assert_eq!(
            path(&env, &json!({"path": "a/b", "base": "staged_path"})).unwrap(),
            staged.join("a/b")
        );
        assert_eq!(
            path(&env, &json!({"path": "~/x"})).unwrap(),
            root.join("home/x")
        );
        assert!(path(&env, &json!({"path": "../../x", "base": "staged_path"})).is_err());
        // A remove step that resolves to the home folder leaves it alone.
        std::fs::create_dir_all(root.join("home")).unwrap();
        let step =
            json!({"type": "remove", "path": {"path": "", "base": "home"}, "recursive": true});
        run_step(&env, &step).unwrap();
        assert!(root.join("home").is_dir());
        assert!(
            guard_matches(
                &env,
                &json!({"condition": "unless_exists", "path": "nothing", "base": "staged_path"})
            )
            .unwrap()
        );
        assert!(
            !guard_matches(
                &env,
                &json!({"condition": "if_exists", "path": "nothing", "base": "staged_path"})
            )
            .unwrap()
        );

        let placeholders = super::super::record::Placeholders {
            appdir: String::new(),
            prefix: String::new(),
            cellar: String::new(),
            home: String::new(),
        };
        let artifact = Artifact::from_api(
            &json!([":postflight_steps", {":steps": [
                {":type": ":mkdir_p", ":path": {":path": "conf", ":base": ":staged_path"}},
                {":type": ":write", ":path": {":path": "conf/a.txt", ":base": ":staged_path"}, ":content": "v={{version}}"},
                {":type": ":inreplace", ":path": {":path": "conf/a.txt", ":base": ":staged_path"}, ":before": "v=", ":after": "version="},
                {":type": ":symlink", ":source": {":path": "conf/a.txt", ":base": ":staged_path"}, ":target": {":path": "link.txt", ":base": ":staged_path"}, ":uninstall": true},
                {":type": ":touch", ":path": {":path": "skipped", ":base": ":staged_path"}, ":guards": [{":condition": ":if_exists", ":path": "missing", ":base": ":staged_path"}]},
            ]}]),
            &placeholders,
        )
        .unwrap();
        run(&env, &artifact).unwrap();
        assert_eq!(
            std::fs::read_to_string(staged.join("conf/a.txt")).unwrap(),
            "version=2.5.1,99"
        );
        assert!(staged.join("link.txt").is_symlink());
        assert!(!staged.join("skipped").exists());
        undo_symlinks(&env, &artifact).unwrap();
        assert!(!staged.join("link.txt").exists());
        if cfg!(target_os = "macos") {
            assert_eq!(
                terminate_command("Foo", false, false)
                    .unwrap()
                    .unwrap()
                    .display(),
                "/usr/bin/killall Foo"
            );
            assert_eq!(
                terminate_command("Foo Helper", true, true)
                    .unwrap()
                    .unwrap()
                    .display(),
                "/usr/bin/sudo -u root -E -- /usr/bin/pkill -f 'Foo Helper'"
            );
        } else {
            assert!(
                terminate_command("no-such-process-4242", false, false)
                    .unwrap()
                    .is_none()
            );
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn linux_terminate_command_uses_the_shell_kill() {
        struct Child(std::process::Child);
        impl Drop for Child {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let child = Child(
            std::process::Command::new("sleep")
                .arg("4243.5")
                .spawn()
                .unwrap(),
        );
        let pid = child.0.id();
        // Until exec finishes, /proc shows the test's own command line.
        for _ in 0..500 {
            if std::fs::read(format!("/proc/{pid}/cmdline"))
                .is_ok_and(|line| line.starts_with(b"sleep"))
            {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let command = terminate_command(r"^sleep 4243\.5$", true, true)
            .unwrap()
            .unwrap();
        assert_eq!(
            command.display(),
            format!(
                "/usr/bin/sudo -u root -E -- /bin/sh -c 'kill -TERM \"$@\"' sh {}",
                pid
            )
        );
    }
}
