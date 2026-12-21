//! Homebrew 7's declarative post-install steps (`post_install_steps` in the
//! API record), run natively.
//!
//! Each step is `{"type": "...", ...}` with optional `guards` (all must
//! match). Paths are `{"path": "...", "base": "...", "formula": "..."}`
//! where `base` names a formula directory (`prefix`, `bin`, `etc`, `var`,
//! `pkgetc`, ...). Strings may hold `{{token}}` templates.

use crate::api::FormulaRecord;
use crate::cellar::Keg;
use crate::config::Config;
use crate::version::Version;
use anyhow::{Context as _, Result, anyhow, bail};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

struct Runner<'a> {
    config: &'a Config,
    keg: &'a Keg,
    version: String,
}

impl Runner<'_> {
    /// The directory a `base` names.
    fn root(&self, base: &str, formula: Option<&str>) -> Result<PathBuf> {
        let prefix = &self.config.paths.prefix;
        let keg = &self.keg.path;
        let name = &self.keg.name;
        Ok(match base {
            "home" => PathBuf::from(std::env::var("HOME").unwrap_or_default()),
            "temp" => self.config.paths.temp.clone(),
            "homebrew_prefix" => prefix.clone(),
            "formula_pkgetc" => prefix
                .join("etc")
                .join(formula.unwrap_or(name).rsplit('/').next().unwrap_or(name)),
            "formula_opt_prefix" => prefix.join("opt").join(formula.unwrap_or(name)),
            "prefix" => keg.clone(),
            "opt_prefix" => prefix.join("opt").join(name),
            "rack" => self.config.paths.cellar.join(name),
            "bin" | "sbin" | "lib" | "libexec" | "include" | "share" => keg.join(base),
            "frameworks" => keg.join("Frameworks"),
            "pkgshare" => keg.join("share").join(name),
            "bash_completion" => keg.join("etc/bash_completion.d"),
            "zsh_completion" => keg.join("share/zsh/site-functions"),
            "fish_completion" => keg.join("share/fish/vendor_completions.d"),
            "pwsh_completion" => keg.join("share/pwsh/completions"),
            "etc" => prefix.join("etc"),
            "pkgetc" => prefix.join("etc").join(name),
            "var" => prefix.join("var"),
            other => bail!("post-install path base `{other}` is not supported by ferment"),
        })
    }

    /// Expand `{{token}}` templates; unknown tokens stay as written.
    fn expand(&self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(start) = rest.find("{{") {
            out.push_str(&rest[..start]);
            let after = &rest[start + 2..];
            let Some(end) = after.find("}}") else {
                out.push_str(&rest[start..]);
                return out;
            };
            let token = &after[..end];
            let version = Version::new(&self.version);
            let value = match token {
                "HOMEBREW_PREFIX" => Some(self.config.paths.prefix.to_string_lossy().into_owned()),
                "HOMEBREW_CELLAR" => Some(self.config.paths.cellar.to_string_lossy().into_owned()),
                "HOMEBREW_BREW_FILE" => std::env::current_exe()
                    .ok()
                    .map(|exe| exe.to_string_lossy().into_owned()),
                "formula_name" | "name" => Some(self.keg.name.clone()),
                "arch" => Some(self.config.platform.arch_name().to_owned()),
                "user" => std::env::var("USER").ok(),
                "version" => Some(self.version.clone()),
                "version.major" => Some(version.major()),
                "version.major_minor" => Some(version.major_minor()),
                base => self
                    .root(base, None)
                    .ok()
                    .map(|path| path.to_string_lossy().into_owned()),
            };
            match value {
                Some(value) => out.push_str(&value),
                None => {
                    out.push_str("{{");
                    out.push_str(token);
                    out.push_str("}}");
                }
            }
            rest = &after[end + 2..];
        }
        out.push_str(rest);
        out
    }

    fn path(&self, spec: &Value) -> Result<PathBuf> {
        let raw = spec
            .get("path")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("a post-install path has no `path` field: {spec}"))?;
        let expanded = self.expand(raw);
        let base = spec
            .get("base")
            .and_then(Value::as_str)
            .unwrap_or("absolute");
        Ok(match base {
            "absolute" | "relative" => PathBuf::from(expanded),
            other => self
                .root(other, spec.get("formula").and_then(Value::as_str))?
                .join(expanded),
        })
    }

    /// Expand a glob (`*`, `?`, `[..]`, `{a,b}`) into existing paths.
    fn glob(&self, path: &Path) -> Vec<PathBuf> {
        let text = path.to_string_lossy();
        if !text.contains(['*', '?', '[', '{']) {
            return vec![path.to_path_buf()];
        }
        let mut results = Vec::new();
        for alternative in expand_braces(&text) {
            glob_walk(
                PathBuf::from("/"),
                &alternative
                    .trim_start_matches('/')
                    .split('/')
                    .collect::<Vec<_>>(),
                &mut results,
            );
        }
        results.sort();
        results
    }

    fn guard_matches(&self, guard: &Value) -> Result<bool> {
        let condition = guard.get("condition").and_then(Value::as_str).unwrap_or("");
        Ok(match condition {
            "if_exists" | "unless_exists" => {
                // A guard names its path inline (`"path": "...", "base": ...`),
                // as node's does; a step's paths are objects.
                let exists = guard
                    .get("path")
                    .map(|spec| self.path(if spec.is_string() { guard } else { spec }))
                    .transpose()?
                    .is_some_and(|path| self.glob(&path).iter().any(|p| p.exists()));
                exists == (condition == "if_exists")
            }
            "on" => match guard.get("value").and_then(Value::as_str) {
                Some("macos") => self.config.platform.is_macos(),
                Some("linux") => !self.config.platform.is_macos(),
                _ => false,
            },
            other => bail!("post-install guard `{other}` is not supported by ferment"),
        })
    }

    fn run_tool(&self, formula: &str, tool: &str, args: &[String]) -> Result<()> {
        let exe = self
            .config
            .paths
            .prefix
            .join("opt")
            .join(formula)
            .join("bin")
            .join(tool);
        if !exe.exists() {
            // brew skips these cache refreshes when the tool is not installed.
            return Ok(());
        }
        let status = Command::new(&exe)
            .args(args)
            .status()
            .with_context(|| format!("run {}", exe.display()))?;
        if !status.success() {
            bail!("{} failed with {status}", exe.display());
        }
        Ok(())
    }

    fn step(&self, step: &Value) -> Result<()> {
        if let Some(guards) = step.get("guards").and_then(Value::as_array) {
            for guard in guards {
                if !self.guard_matches(guard)? {
                    return Ok(());
                }
            }
        }
        let kind = step.get("type").and_then(Value::as_str).unwrap_or("");
        let field = |name: &str| {
            step.get(name)
                .ok_or_else(|| anyhow!("post-install step `{kind}` has no `{name}`"))
        };
        let flag = |name: &str| step.get(name).and_then(Value::as_bool).unwrap_or(false);
        match kind {
            "mkdir_p" => std::fs::create_dir_all(self.path(field("path")?)?)?,
            "mkdir" => {
                let path = self.path(field("path")?)?;
                if !path.is_dir() {
                    std::fs::create_dir(&path)?;
                }
            }
            "touch" => {
                let path = self.path(field("path")?)?;
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&path)?;
            }
            "move" | "copy" => {
                let sources = self.glob(&self.path(field("source")?)?);
                let target = self.path(field("target")?)?;
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                for source in sources.into_iter().filter(|source| source.exists()) {
                    let dest = if target.is_dir() {
                        target.join(source.file_name().unwrap_or_default())
                    } else {
                        target.clone()
                    };
                    let overwrite = step
                        .get("overwrite")
                        .and_then(Value::as_bool)
                        .unwrap_or(kind == "copy")
                        || flag("force");
                    if dest.exists()
                        && !overwrite
                        && (kind == "copy" || step.get("overwrite").is_some())
                    {
                        continue;
                    }
                    if dest.exists() && dest != source {
                        let _ = crate::install::make_writable_and_remove(&dest);
                        let _ = std::fs::remove_file(&dest);
                    }
                    if kind == "move" {
                        std::fs::rename(&source, &dest).with_context(|| {
                            format!("move {} to {}", source.display(), dest.display())
                        })?;
                    } else {
                        let status = Command::new("cp")
                            .arg("-R")
                            .arg(&source)
                            .arg(&dest)
                            .status()?;
                        if !status.success() {
                            bail!("copy {} to {} failed", source.display(), dest.display());
                        }
                    }
                }
            }
            "remove" => {
                let paths = field("paths")?.as_array().cloned().unwrap_or_default();
                let link_filter = step.get("symlink_target_contains").and_then(Value::as_str);
                let content_filter = step.get("content_contains").and_then(Value::as_str);
                for spec in paths {
                    for path in self.glob(&self.path(&spec)?) {
                        if let Some(needle) = link_filter
                            && !std::fs::read_link(&path)
                                .is_ok_and(|target| target.to_string_lossy().contains(needle))
                        {
                            continue;
                        }
                        if let Some(needle) = content_filter
                            && !std::fs::read_to_string(&path)
                                .is_ok_and(|text| text.contains(needle))
                        {
                            continue;
                        }
                        let is_dir =
                            std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir());
                        if is_dir && flag("recursive") {
                            crate::install::make_writable_and_remove(&path)?;
                        } else if !is_dir {
                            let _ = std::fs::remove_file(&path);
                        }
                    }
                }
            }
            "inreplace" => {
                let path = self.path(field("path")?)?;
                let before = self.expand(field("before")?.as_str().unwrap_or(""));
                let after = self.expand(field("after")?.as_str().unwrap_or(""));
                let text = std::fs::read_to_string(&path)
                    .with_context(|| format!("read {}", path.display()))?;
                let replaced = if flag("regexp") {
                    let options = field("regexp_options")
                        .ok()
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    let pattern = ferment_rb::ruby_regex(&before, options).map_err(|what| {
                        anyhow::anyhow!(
                            "the inreplace pattern /{before}/ uses {what}, which ferment cannot run"
                        )
                    })?;
                    ferment_rb::ruby_replace(&pattern, &text, &after, flag("first_only"))
                } else if flag("first_only") {
                    text.replacen(&before, &after, 1)
                } else {
                    text.replace(&before, &after)
                };
                if replaced == text && !flag("skip_audit") {
                    bail!(
                        "inreplace failed: `{before}` was not found in {}",
                        path.display()
                    );
                }
                // brew's atomic_write keeps the file's mode (pear stays executable).
                let mode = std::fs::metadata(&path).map(|meta| meta.permissions());
                crate::store::write_atomic(&path, replaced.as_bytes())?;
                if let Ok(mode) = mode {
                    std::fs::set_permissions(&path, mode)
                        .with_context(|| format!("restore the mode of {}", path.display()))?;
                }
            }
            "symlink" => {
                let source_spec = field("source")?;
                let target = self.path(field("target")?)?;
                let relative = source_spec.get("base").and_then(Value::as_str) == Some("relative");
                let sources = if flag("source_glob") {
                    self.glob(&self.path(source_spec)?)
                } else {
                    vec![self.path(source_spec)?]
                };
                if let Some(parent) = target.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                let into_dir = sources.len() > 1 || target.is_dir();
                if into_dir {
                    std::fs::create_dir_all(&target)?;
                }
                for source in sources {
                    let link = if into_dir {
                        target.join(source.file_name().unwrap_or_default())
                    } else {
                        target.clone()
                    };
                    if flag("force")
                        || std::fs::symlink_metadata(&link)
                            .is_ok_and(|meta| meta.file_type().is_symlink())
                    {
                        let _ = std::fs::remove_file(&link);
                    }
                    let destination = if relative {
                        PathBuf::from(
                            source_spec
                                .get("path")
                                .and_then(Value::as_str)
                                .unwrap_or(""),
                        )
                    } else {
                        source
                    };
                    std::os::unix::fs::symlink(&destination, &link).with_context(|| {
                        format!("symlink {} -> {}", link.display(), destination.display())
                    })?;
                }
            }
            "link_dir" | "link_children" => {
                let source = self.path(field("source")?)?;
                let target = match step.get("target") {
                    Some(spec) if spec.get("base").is_some() => self.path(spec)?,
                    Some(spec) => self
                        .root("homebrew_prefix", None)?
                        .join(self.expand(spec.get("path").and_then(Value::as_str).unwrap_or(""))),
                    None => self.config.paths.prefix.clone(),
                };
                if kind == "link_children" {
                    let prefix =
                        self.expand(step.get("prefix").and_then(Value::as_str).unwrap_or(""));
                    let suffix =
                        self.expand(step.get("suffix").and_then(Value::as_str).unwrap_or(""));
                    std::fs::create_dir_all(&target)?;
                    for entry in std::fs::read_dir(&source)?.flatten() {
                        let name =
                            format!("{prefix}{}{suffix}", entry.file_name().to_string_lossy());
                        let link = target.join(name);
                        let _ = std::fs::remove_file(&link);
                        std::os::unix::fs::symlink(
                            crate::link::relative_path(&target, &entry.path()),
                            &link,
                        )?;
                    }
                } else {
                    let mut stack = vec![source.clone()];
                    while let Some(dir) = stack.pop() {
                        for entry in std::fs::read_dir(&dir)?.flatten() {
                            if entry.file_name() == ".DS_Store" {
                                continue;
                            }
                            let path = entry.path();
                            let Ok(relative) = path.strip_prefix(&source) else {
                                continue;
                            };
                            let dest = target.join(relative);
                            if entry.file_type()?.is_dir() {
                                std::fs::create_dir_all(&dest)?;
                                stack.push(path);
                            } else if !dest.is_dir() {
                                let _ = std::fs::remove_file(&dest);
                                if let Some(parent) = dest.parent() {
                                    std::fs::create_dir_all(parent)?;
                                    std::os::unix::fs::symlink(
                                        crate::link::relative_path(parent, &path),
                                        &dest,
                                    )?;
                                }
                            }
                        }
                    }
                }
            }
            "write" => {
                let path = self.path(field("path")?)?;
                if flag("overwrite") || !path.exists() {
                    if let Some(parent) = path.parent() {
                        std::fs::create_dir_all(parent)?;
                    }
                    let content = self.expand(field("content")?.as_str().unwrap_or(""));
                    crate::store::write_atomic(&path, content.as_bytes())?;
                }
            }
            "run" => {
                let command = field("command")?;
                let program = match command.get("base").and_then(Value::as_str) {
                    None | Some("") | Some("relative") => PathBuf::from(
                        self.expand(command.get("path").and_then(Value::as_str).unwrap_or("")),
                    ),
                    Some(_) => self.path(command)?,
                };
                let args: Vec<String> = step
                    .get("args")
                    .and_then(Value::as_array)
                    .map(|args| {
                        args.iter()
                            .filter_map(Value::as_str)
                            .map(|arg| self.expand(arg))
                            .collect()
                    })
                    .unwrap_or_default();
                // ca-certificates' bundle script takes seconds; build the same
                // bytes natively when the step and script are the known ones,
                // and run the script on any error.
                if self.keg.name == "ca-certificates"
                    && step.as_object().is_some_and(|object| object.len() == 3)
                    && let [source, destination] = args.as_slice()
                    && crate::ca_bundle::is_known_script(&program)
                    && crate::ca_bundle::build(Path::new(source), Path::new(destination)).is_ok()
                {
                    return Ok(());
                }
                let mut process = Command::new(&program);
                process.args(&args);
                if let Some(env) = step.get("env").and_then(Value::as_object) {
                    for (key, value) in env {
                        process.env(key, self.expand(value.as_str().unwrap_or("")));
                    }
                }
                if let Some(dir) = step.get("chdir") {
                    process.current_dir(self.path(dir)?);
                }
                if let Some(input) = step.get("stdin_path") {
                    process.stdin(std::fs::File::open(self.path(input)?)?);
                }
                // `output()` captures both streams unless they are set here.
                if step.get("stdout_path").is_none() {
                    process.stdout(if flag("print_stdout") {
                        std::process::Stdio::inherit()
                    } else {
                        std::process::Stdio::null()
                    });
                }
                process.stderr(if flag("suppress_stderr") {
                    std::process::Stdio::null()
                } else {
                    std::process::Stdio::inherit()
                });
                let output = process
                    .output()
                    .with_context(|| format!("run {}", program.display()))?;
                if !output.status.success() && !flag("allow_failure") {
                    bail!(
                        "{} {} failed with {}",
                        program.display(),
                        args.join(" "),
                        output.status
                    );
                }
                if let Some(out) = step.get("stdout_path")
                    && output.status.success()
                {
                    crate::store::write_atomic(&self.path(out)?, &output.stdout)?;
                }
            }
            "set_permissions" => {
                let mode_spec = step
                    .get("permissions")
                    .and_then(Value::as_str)
                    .unwrap_or("0755")
                    .to_owned();
                let recursive = !flag("non_recursive");
                for spec in field("paths")?.as_array().cloned().unwrap_or_default() {
                    for path in self.glob(&self.path(&spec)?) {
                        let mut stack = vec![path];
                        while let Some(path) = stack.pop() {
                            use std::os::unix::fs::PermissionsExt as _;
                            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                                continue;
                            };
                            if meta.file_type().is_symlink() {
                                continue;
                            }
                            let mode =
                                apply_mode(&mode_spec, meta.permissions().mode(), meta.is_dir())?;
                            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))?;
                            if recursive && meta.is_dir() {
                                stack.extend(
                                    std::fs::read_dir(&path)?
                                        .flatten()
                                        .map(|entry| entry.path()),
                                );
                            }
                        }
                    }
                }
            }
            "warn" => crate::ui::warn(&self.expand(field("message")?.as_str().unwrap_or(""))),
            "compile_gsettings_schemas" => {
                let path = self.path(field("path")?)?;
                self.run_tool(
                    "glib",
                    "glib-compile-schemas",
                    &[path.to_string_lossy().into_owned()],
                )?;
            }
            "gio_querymodules" => {
                let path = self.path(field("path")?)?;
                self.run_tool(
                    "glib",
                    "gio-querymodules",
                    &[path.to_string_lossy().into_owned()],
                )?;
            }
            "gdk_pixbuf_query_loaders" => {
                self.run_tool(
                    "gdk-pixbuf",
                    "gdk-pixbuf-query-loaders",
                    &["--update-cache".to_owned()],
                )?;
            }
            "gtk_update_icon_cache" => {
                let path = self.path(field("path")?)?.to_string_lossy().into_owned();
                let args = ["-q".to_owned(), "-t".to_owned(), "-f".to_owned(), path];
                if self.config.paths.opt().join("gtk4").exists() {
                    self.run_tool("gtk4", "gtk4-update-icon-cache", &args)?;
                } else {
                    self.run_tool("gtk+3", "gtk3-update-icon-cache", &args)?;
                }
            }
            "update_mime_database" => {
                let path = self.path(field("path")?)?;
                self.run_tool(
                    "shared-mime-info",
                    "update-mime-database",
                    &[path.to_string_lossy().into_owned()],
                )?;
            }
            "update_desktop_database" => {
                let path = self.path(field("path")?)?;
                self.run_tool(
                    "desktop-file-utils",
                    "update-desktop-database",
                    &[path.to_string_lossy().into_owned()],
                )?;
            }
            "install_gzipped_executable" => {
                let source = self.path(field("source")?)?;
                let target = self.path(field("target")?)?;
                if source.exists() {
                    use std::io::Read as _;
                    let mut data = Vec::new();
                    flate2::read::GzDecoder::new(std::fs::File::open(&source)?)
                        .read_to_end(&mut data)?;
                    crate::store::write_atomic(&target, &data)?;
                    use std::os::unix::fs::PermissionsExt as _;
                    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o755))?;
                    std::fs::remove_file(&source)?;
                }
            }
            "change_dylib_id" => {
                let source = self.path(field("source")?)?;
                let id = self.expand(field("id")?.as_str().unwrap_or(""));
                // `install_name_tool -id`, done natively: install_name_tool
                // needs the Command Line Tools, which macOS lacks by default.
                let outcome = ferment_reloc::edit_macho_file(&source, &mut |_, kind, _| {
                    if kind == ferment_reloc::PathCmd::Id {
                        ferment_reloc::PathEdit::Replace(id.as_bytes().to_vec())
                    } else {
                        ferment_reloc::PathEdit::Keep
                    }
                })
                .with_context(|| {
                    format!(
                        "set the install name of {} to {id}. Check that it is a Mach-O dylib",
                        source.display()
                    )
                })?;
                if outcome.needs_signing {
                    let _ = ferment_reloc::codesign_adhoc(std::slice::from_ref(&source));
                }
            }
            "terminate_process" => {
                let name = self.expand(field("name")?.as_str().unwrap_or(""));
                let full = step.get("match").and_then(Value::as_str) == Some("full");
                let stopped = if cfg!(target_os = "macos") {
                    let output = if full {
                        Command::new("pkill").arg("-f").arg(&name).output()
                    } else {
                        Command::new("killall").arg(&name).output()
                    };
                    output.is_ok_and(|out| out.status.success())
                } else {
                    crate::process::terminate(&name, full)?
                };
                if flag("must_succeed") && !stopped {
                    bail!("could not stop {name}");
                }
            }
            "init_data_dir" => {
                let path = self.path(field("path")?)?;
                std::fs::create_dir_all(&path)?;
                let using = step.get("using").and_then(Value::as_str).unwrap_or("");
                let (marker, program, args): (&str, &str, Vec<String>) = match using {
                    "postgresql_initdb" => (
                        "PG_VERSION",
                        "initdb",
                        vec![
                            format!(
                                "--locale={}",
                                step.get("locale")
                                    .and_then(Value::as_str)
                                    .unwrap_or("en_US.UTF-8")
                            ),
                            "-E".into(),
                            "UTF-8".into(),
                            path.to_string_lossy().into_owned(),
                        ],
                    ),
                    "mysql_initialize" => (
                        "mysql/general_log.CSM",
                        "mysqld",
                        vec![
                            "--initialize-insecure".into(),
                            format!("--user={}", std::env::var("USER").unwrap_or_default()),
                            format!("--basedir={}", self.keg.path.display()),
                            format!("--datadir={}", path.display()),
                            "--tmpdir=/tmp".into(),
                        ],
                    ),
                    "mariadb_install_db" => (
                        "mysql/user.frm",
                        "mysql_install_db",
                        vec![
                            "--verbose".into(),
                            format!("--user={}", std::env::var("USER").unwrap_or_default()),
                            format!("--basedir={}", self.keg.path.display()),
                            format!("--datadir={}", path.display()),
                            "--tmpdir=/tmp".into(),
                        ],
                    ),
                    other => bail!("init_data_dir using `{other}` is not supported by ferment"),
                };
                if !path.join(marker).exists() {
                    let program = self.keg.path.join("bin").join(program);
                    let status = Command::new(&program)
                        .args(&args)
                        .env_remove("TMPDIR")
                        .status()
                        .with_context(|| format!("run {}", program.display()))?;
                    if !status.success() {
                        bail!("{} failed with {status}", program.display());
                    }
                }
            }
            other => {
                let ctx = crate::post_install_actions::ActionContext {
                    config: self.config,
                    keg: &self.keg.path,
                    name: &self.keg.name,
                    version: &self.version,
                };
                if !crate::post_install_actions::run(other, step, &ctx)? {
                    bail!(
                        "the post-install step `{other}` is not supported by ferment yet. Update with `fm self-update`, then run `fm postinstall {}`",
                        self.keg.name
                    );
                }
            }
        }
        Ok(())
    }
}

/// Apply a chmod mode, octal (`0755`) or symbolic (`u+w`, `go-w,a+rX`), to
/// the current mode bits.
fn apply_mode(spec: &str, current: u32, is_dir: bool) -> Result<u32> {
    if let Ok(octal) = u32::from_str_radix(spec, 8) {
        return Ok(octal);
    }
    let mut mode = current & 0o7777;
    for clause in spec.split(',') {
        let operator_at = clause.find(['+', '-', '=']).ok_or_else(|| {
            anyhow!("post-install permissions `{spec}` are not a chmod mode such as 0755 or u+w")
        })?;
        let (who, rest) = clause.split_at(operator_at);
        let mut mask = 0u32;
        for ch in if who.is_empty() {
            "a".chars()
        } else {
            who.chars()
        } {
            mask |= match ch {
                'u' => 0o4700,
                'g' => 0o2070,
                'o' => 0o0007,
                'a' => 0o6777,
                _ => bail!(
                    "post-install permissions `{spec}` use an unknown class `{ch}`; use u, g, o or a"
                ),
            };
        }
        let operator = rest.as_bytes()[0];
        let mut bits = 0u32;
        for ch in rest[1..].chars() {
            bits |= match ch {
                'r' => 0o444,
                'w' => 0o222,
                'x' => 0o111,
                'X' if is_dir || current & 0o111 != 0 => 0o111,
                'X' => 0,
                's' => 0o6000,
                't' => 0o1000,
                _ => bail!(
                    "post-install permissions `{spec}` use an unknown permission `{ch}`; use r, w, x, X, s or t"
                ),
            };
        }
        let bits = bits & mask;
        mode = match operator {
            b'+' => mode | bits,
            b'-' => mode & !bits,
            _ => (mode & !mask) | bits,
        };
    }
    Ok(mode)
}

/// Expand `{a,b}` alternatives (no nesting needed for Homebrew data).
fn expand_braces(pattern: &str) -> Vec<String> {
    let (Some(open), Some(close)) = (pattern.find('{'), pattern.find('}')) else {
        return vec![pattern.to_owned()];
    };
    if close < open {
        return vec![pattern.to_owned()];
    }
    pattern[open + 1..close]
        .split(',')
        .flat_map(|choice| {
            expand_braces(&format!(
                "{}{choice}{}",
                &pattern[..open],
                &pattern[close + 1..]
            ))
        })
        .collect()
}

/// Match one path segment against a glob segment (`*`, `?`, `[..]`).
fn segment_matches(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    fn go(p: &[char], n: &[char]) -> bool {
        match p.first() {
            None => n.is_empty(),
            Some('*') => (0..=n.len()).any(|skip| go(&p[1..], &n[skip..])),
            Some('?') => !n.is_empty() && go(&p[1..], &n[1..]),
            Some('[') => {
                let Some(end) = p.iter().position(|c| *c == ']') else {
                    return false;
                };
                !n.is_empty() && p[1..end].contains(&n[0]) && go(&p[end + 1..], &n[1..])
            }
            Some(c) => n.first() == Some(c) && go(&p[1..], &n[1..]),
        }
    }
    (name.first() != Some(&'.') || pattern.first() == Some(&'.')) && go(&pattern, &name)
}

fn glob_walk(base: PathBuf, segments: &[&str], out: &mut Vec<PathBuf>) {
    let Some((first, rest)) = segments.split_first() else {
        if base.exists() || std::fs::symlink_metadata(&base).is_ok() {
            out.push(base);
        }
        return;
    };
    if first.contains(['*', '?', '[']) {
        let Ok(entries) = std::fs::read_dir(&base) else {
            return;
        };
        for entry in entries.flatten() {
            if segment_matches(first, &entry.file_name().to_string_lossy()) {
                glob_walk(entry.path(), rest, out);
            }
        }
    } else {
        glob_walk(base.join(first), rest, out);
    }
}

/// Run every post-install step of `record` against `keg`.
pub fn run(config: &Config, keg: &Keg, record: &FormulaRecord) -> Result<()> {
    let runner = Runner {
        config,
        keg,
        version: record.version().to_owned(),
    };
    for step in &record.post_install_steps {
        runner.step(step)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn symbolic_modes() {
        assert_eq!(apply_mode("u+w", 0o555, false).unwrap(), 0o755);
        assert_eq!(apply_mode("go-w", 0o777, false).unwrap(), 0o755);
        assert_eq!(apply_mode("0644", 0o777, false).unwrap(), 0o644);
        assert_eq!(apply_mode("a+rX", 0o600, true).unwrap(), 0o755);
        assert_eq!(apply_mode("u=rw,go=r", 0o777, false).unwrap(), 0o644);
    }

    #[test]
    fn globs_and_braces() {
        assert_eq!(
            expand_braces("/etc/{my.cnf,mysql/my.cnf}"),
            ["/etc/my.cnf", "/etc/mysql/my.cnf"]
        );
        assert!(segment_matches("bundler-*", "bundler-2.5.0"));
        assert!(!segment_matches("*", ".hidden"));
        assert!(segment_matches("lib[ab]", "liba"));
    }

    #[test]
    fn steps_create_links_and_templates() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::from_env();
        config.paths.prefix = dir.path().to_path_buf();
        config.paths.cellar = dir.path().join("Cellar");
        let keg = Keg::new(&config.paths, "pg", "17.2");
        std::fs::create_dir_all(keg.path.join("bin")).unwrap();
        std::fs::write(keg.path.join("bin/psql"), b"x").unwrap();
        let record: FormulaRecord = serde_json::from_value(serde_json::json!({
            "stable_version": "17.2",
            "post_install_steps": [
                {"type": "mkdir_p", "path": {"base": "var", "path": "lib/{{name}}"}},
                {"type": "link_children", "source": {"base": "prefix", "path": "bin"},
                 "target": {"base": "homebrew_prefix", "path": "bin"}, "suffix": "-{{version.major}}"},
                {"type": "write", "path": {"base": "pkgetc", "path": "v"}, "content": "{{version.major_minor}}"},
                {"type": "touch", "path": {"base": "var", "path": "log/x.log"},
                 "guards": [{"condition": "on", "value": "nonexistent-os", "id": "1"}]}
            ]
        }))
        .unwrap();
        run(&config, &keg, &record).unwrap();
        assert!(dir.path().join("var/lib/pg").is_dir());
        assert_eq!(
            std::fs::read_link(dir.path().join("bin/psql-17")).unwrap(),
            Path::new("../Cellar/pg/17.2/bin/psql")
        );
        assert_eq!(
            std::fs::read_to_string(dir.path().join("etc/pg/v")).unwrap(),
            "17.2"
        );
        assert!(!dir.path().join("var/log/x.log").exists());
    }

    /// node's steps from the API: the `remove` guard gives its path inline.
    #[test]
    fn node_npm_steps_run_twice() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::from_env();
        config.paths.prefix = dir.path().to_path_buf();
        config.paths.cellar = dir.path().join("Cellar");
        let keg = Keg::new(&config.paths, "node", "26.15.1_2");
        let npm = keg.path.join("libexec/lib/node_modules/npm");
        std::fs::create_dir_all(npm.join("bin")).unwrap();
        std::fs::write(npm.join("bin/npm-cli.js"), b"x").unwrap();
        std::fs::write(npm.join("bin/npx-cli.js"), b"x").unwrap();
        let record: FormulaRecord = serde_json::from_value(serde_json::json!({
            "stable_version": "26.15.1",
            "post_install_steps": [
                {"type": "mkdir_p", "path": {"path": "{{HOMEBREW_PREFIX}}/lib/node_modules"}},
                {"type": "remove", "recursive": true,
                 "paths": [{"path": "{{HOMEBREW_PREFIX}}/lib/node_modules/npm"}],
                 "guards": [{"condition": "if_exists", "id": "1",
                             "path": "{{HOMEBREW_PREFIX}}/lib/node_modules/npm"}]},
                {"type": "copy", "recursive": true,
                 "source": {"path": "{{libexec}}/lib/node_modules/npm"},
                 "target": {"path": "{{HOMEBREW_PREFIX}}/lib/node_modules"}},
                {"type": "symlink", "force": true,
                 "source": {"path": "{{HOMEBREW_PREFIX}}/lib/node_modules/npm/bin/npm-cli.js"},
                 "target": {"path": "{{bin}}/npm"}}
            ]
        }))
        .unwrap();
        for _ in 0..2 {
            run(&config, &keg, &record).unwrap();
        }
        assert!(
            dir.path()
                .join("lib/node_modules/npm/bin/npx-cli.js")
                .is_file()
        );
        assert_eq!(
            std::fs::read_link(keg.path.join("bin/npm")).unwrap(),
            dir.path().join("lib/node_modules/npm/bin/npm-cli.js")
        );
    }
}
