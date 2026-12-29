//! Cask engine (plan fm-0005): install, upgrade, uninstall and zap macOS
//! casks on the same `Caskroom` as brew.
//!
//! Layout: `record` decodes API records into artifacts, `state` reads and
//! writes the Caskroom metadata, `fetch` downloads into brew's cache,
//! `container` extracts archives and disk images, `artifacts` installs and
//! removes each artifact kind, `directives` runs `uninstall`/`zap` stanzas,
//! `steps` runs declarative pre/postflight steps, `system` is the single
//! place that runs privileged or session-changing commands, and
//! `installer` ties them together.

mod approval;
pub mod artifacts;
pub mod container;
pub mod directives;
pub mod fetch;
pub mod flight;
pub mod installer;
pub mod record;
pub mod refresh;
pub mod state;
pub mod steps;
pub mod system;

use anyhow::{Result, bail};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// Target directory settings: config key and brew's default. A leading `~`
/// is the user's home.
pub const DIRS: [(&str, &str); 16] = [
    ("appdir", "/Applications"),
    ("appimagedir", "~/Applications"),
    ("keyboard_layoutdir", "/Library/Keyboard Layouts"),
    ("colorpickerdir", "~/Library/ColorPickers"),
    ("prefpanedir", "~/Library/PreferencePanes"),
    ("qlplugindir", "~/Library/QuickLook"),
    ("mdimporterdir", "~/Library/Spotlight"),
    ("dictionarydir", "~/Library/Dictionaries"),
    ("fontdir", "~/Library/Fonts"),
    ("servicedir", "~/Library/Services"),
    ("input_methoddir", "~/Library/Input Methods"),
    ("internet_plugindir", "~/Library/Internet Plug-Ins"),
    (
        "audio_unit_plugindir",
        "~/Library/Audio/Plug-Ins/Components",
    ),
    ("vst_plugindir", "~/Library/Audio/Plug-Ins/VST"),
    ("vst3_plugindir", "~/Library/Audio/Plug-Ins/VST3"),
    ("screen_saverdir", "~/Library/Screen Savers"),
];

/// brew's default for a directory setting on this OS: the macOS defaults in
/// [`DIRS`], with Linux's own (`extend/os/linux/cask/config.rb`).
fn default_dir(key: &str, mac_default: &str) -> String {
    if !cfg!(target_os = "linux") {
        return mac_default.to_owned();
    }
    match key {
        "appdir" => "~/.config/apps".to_owned(),
        "appimagedir" => "~/Applications".to_owned(),
        "vst_plugindir" => "~/.vst".to_owned(),
        "vst3_plugindir" => "~/.vst3".to_owned(),
        "fontdir" => format!(
            "{}/fonts",
            std::env::var("HOMEBREW_XDG_DATA_HOME")
                .ok()
                .filter(|dir| !dir.is_empty())
                .unwrap_or_else(|| "~/.local/share".to_owned())
        ),
        _ => mac_default.to_owned(),
    }
}

/// The `appdir` in use: `HOMEBREW_CASK_OPTS=--appdir=...`, else brew's
/// default, `/Applications` on macOS and `~/.config/apps` on Linux.
pub fn appdir() -> String {
    std::env::var("HOMEBREW_CASK_OPTS")
        .ok()
        .and_then(|opts| {
            opts.split_whitespace()
                .find_map(|opt| opt.strip_prefix("--appdir=").map(str::to_owned))
        })
        .unwrap_or_else(|| {
            record::expand_tilde(&default_dir("appdir", "/Applications"), &home())
                .to_string_lossy()
                .into_owned()
        })
}

/// The user's home directory, from `HOME` only (so a scratch `HOME` keeps
/// every `~` path inside the scratch directory).
pub fn home() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/var/empty"))
}

/// Per-cask directory and language settings, stored as
/// `Caskroom/<token>/.metadata/config.json` (`{"default", "env", "explicit"}`).
/// Lookups use explicit flags, then `HOMEBREW_CASK_OPTS`, then defaults.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct CaskConfig {
    pub default: Map<String, Value>,
    pub env: Map<String, Value>,
    pub explicit: Map<String, Value>,
}

impl CaskConfig {
    /// brew's defaults for `home`. `languages` is added only when a cask
    /// needs it, because reading it costs a `defaults` process.
    pub fn defaults(home: &Path) -> CaskConfig {
        let default = DIRS
            .iter()
            .map(|(key, value)| {
                (
                    key.to_string(),
                    Value::String(
                        record::expand_tilde(&default_dir(key, value), home)
                            .to_string_lossy()
                            .into_owned(),
                    ),
                )
            })
            .collect();
        CaskConfig {
            default,
            env: Map::new(),
            explicit: Map::new(),
        }
    }

    /// The effective directory for a config key such as `appdir`.
    pub fn dir(&self, key: &str) -> PathBuf {
        [&self.explicit, &self.env, &self.default]
            .into_iter()
            .find_map(|layer| layer.get(key).and_then(Value::as_str))
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let default = DIRS.iter().find(|(name, _)| *name == key).map_or_else(
                    || "/var/empty".to_owned(),
                    |(name, value)| default_dir(name, value),
                );
                record::expand_tilde(&default, &home())
            })
    }

    /// Languages in preference order: explicit, then environment, then system.
    pub fn languages(&self) -> Vec<String> {
        [&self.explicit, &self.env, &self.default]
            .into_iter()
            .filter_map(|layer| layer.get("languages").and_then(Value::as_array))
            .flatten()
            .filter_map(|item| item.as_str().map(str::to_owned))
            .collect()
    }

    pub fn to_json(&self) -> Value {
        let mut out = Map::new();
        out.insert("default".into(), Value::Object(self.default.clone()));
        out.insert("env".into(), Value::Object(self.env.clone()));
        out.insert("explicit".into(), Value::Object(self.explicit.clone()));
        Value::Object(out)
    }

    pub fn from_json(value: &Value) -> CaskConfig {
        let layer = |name: &str| {
            value
                .get(name)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default()
        };
        CaskConfig {
            default: layer("default"),
            env: layer("env"),
            explicit: layer("explicit"),
        }
    }

    /// The config for an install: fresh defaults, the saved settings of an
    /// installed version, then the current environment and flags on top.
    pub fn for_install(
        home: &Path,
        saved: Option<&CaskConfig>,
        options: &CaskOptions,
    ) -> CaskConfig {
        let mut config = CaskConfig::defaults(home);
        if let Some(saved) = saved {
            config.env = saved.env.clone();
            config.explicit = saved.explicit.clone();
            if let Some(languages) = saved.default.get("languages") {
                config.default.insert("languages".into(), languages.clone());
            }
        }
        config.env.extend(options.env.clone());
        config.explicit.extend(options.explicit.clone());
        config
    }
}

/// Cask flags from the command line and `HOMEBREW_CASK_OPTS`.
#[derive(Debug, Clone)]
pub struct CaskOptions {
    /// `--appdir=` and friends plus `languages`, from the command line.
    pub explicit: Map<String, Value>,
    /// The same keys from `HOMEBREW_CASK_OPTS`.
    pub env: Map<String, Value>,
    pub require_sha: bool,
    pub binaries: bool,
    pub quarantine: bool,
    pub adopt: bool,
    pub skip_cask_deps: bool,
    /// `reinstall --zap`.
    pub zap: bool,
    pub no_quit: bool,
    pub force: bool,
    pub dry_run: bool,
    pub verbose: bool,
    pub quiet: bool,
    /// Run executables shipped in cask downloads (generated completions,
    /// installer and uninstall scripts, `run` steps). `FERMENT_CASK_NO_SCRIPTS`
    /// turns this off.
    pub run_scripts: bool,
}

impl Default for CaskOptions {
    fn default() -> CaskOptions {
        CaskOptions {
            explicit: Map::new(),
            env: Map::new(),
            require_sha: false,
            binaries: true,
            // brew quarantines downloads only on macOS.
            quarantine: cfg!(target_os = "macos"),
            adopt: false,
            skip_cask_deps: false,
            zap: false,
            no_quit: false,
            force: false,
            dry_run: false,
            verbose: false,
            quiet: false,
            run_scripts: true,
        }
    }
}

/// Split `HOMEBREW_CASK_OPTS` like a POSIX shell (quotes and backslashes).
pub fn shell_split(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut in_word = false;
    let mut chars = text.chars();
    let mut quote: Option<char> = None;
    while let Some(ch) = chars.next() {
        match (quote, ch) {
            (Some(open), ch) if ch == open => quote = None,
            (Some('"'), '\\') => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            (Some(_), ch) => current.push(ch),
            (None, '\'' | '"') => {
                quote = Some(ch);
                in_word = true;
            }
            (None, '\\') => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
                in_word = true;
            }
            (None, ch) if ch.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut current));
                    in_word = false;
                }
            }
            (None, ch) => {
                current.push(ch);
                in_word = true;
            }
        }
    }
    if in_word {
        words.push(current);
    }
    words
}

/// The command-line flag for a directory key: `input_methoddir` →
/// `--input-methoddir`.
pub fn dir_flag(key: &str) -> String {
    format!("--{}", key.replace('_', "-"))
}

/// Apply one `--flag[=value]` from the command line or `HOMEBREW_CASK_OPTS`
/// to `layer` and `options`. Returns `false` for a flag this parser does not
/// know. Directory values have `~` expanded against `home`.
pub fn apply_flag(
    flag: &str,
    value: Option<&str>,
    layer: &mut Map<String, Value>,
    options: &mut CaskOptions,
    home: &Path,
) -> Result<bool> {
    if let Some((key, _)) = DIRS.iter().find(|(key, _)| dir_flag(key) == flag) {
        let Some(value) = value.filter(|value| !value.is_empty()) else {
            bail!(
                "{flag} needs a directory, for example {flag}=~/Applications. Give a path after `=`"
            );
        };
        let path = record::expand_tilde(value, home);
        let path = if path.is_relative() {
            std::env::current_dir().unwrap_or_default().join(path)
        } else {
            path
        };
        layer.insert(
            key.to_string(),
            Value::String(path.to_string_lossy().into_owned()),
        );
        return Ok(true);
    }
    match flag {
        "--language" => {
            let Some(value) = value.filter(|value| !value.is_empty()) else {
                bail!(
                    "--language needs a list of languages, for example --language=de,en. Give one or more after `=`"
                );
            };
            let list = value
                .split(',')
                .map(|item| Value::String(item.trim().to_owned()))
                .collect();
            layer.insert("languages".into(), Value::Array(list));
        }
        "--require-sha" => options.require_sha = true,
        "--no-binaries" => options.binaries = false,
        "--binaries" => options.binaries = true,
        "--no-quarantine" => options.quarantine = false,
        "--quarantine" => options.quarantine = true,
        _ => return Ok(false),
    }
    Ok(true)
}

/// Read `HOMEBREW_CASK_OPTS` into `options.env` and the boolean flags.
/// Unknown items are ignored with a warning, like brew.
pub fn apply_env_opts(options: &mut CaskOptions, home: &Path) -> Result<()> {
    let Ok(text) = std::env::var("HOMEBREW_CASK_OPTS") else {
        return Ok(());
    };
    let mut layer = std::mem::take(&mut options.env);
    for word in shell_split(&text) {
        let (flag, value) = match word.split_once('=') {
            Some((flag, value)) => (flag.to_owned(), Some(value.to_owned())),
            None => (word.clone(), None),
        };
        if !apply_flag(&flag, value.as_deref(), &mut layer, options, home)? {
            crate::ui::warn(&format!(
                "HOMEBREW_CASK_OPTS contains `{word}`, which ferment ignores. Only --<dir>dir=, --language=, --require-sha and --[no-]binaries are read from it"
            ));
        }
    }
    options.env = layer;
    Ok(())
}

/// Refuse to touch a path outside the system temporary directory while
/// unit tests run, so a test bug can never reach `/Applications`,
/// `~/Library` or a real prefix.
pub(crate) fn guard(path: &Path) -> Result<()> {
    if cfg!(test) {
        let temp = std::env::temp_dir();
        let private = Path::new("/private").join(temp.strip_prefix("/").unwrap_or(&temp));
        if !(path.starts_with(&temp)
            || path.starts_with(&private)
            || path.starts_with("/private/tmp")
            || path.starts_with("/tmp"))
        {
            bail!(
                "test safety guard: refusing to change {} outside the temporary directory",
                path.display()
            );
        }
    }
    Ok(())
}

/// Join a relative path from a cask record onto `root`, refusing absolute
/// paths and `..` so a path cannot leave `root`.
pub fn inside(root: &Path, relative: &str) -> Result<PathBuf> {
    let mut out = root.to_path_buf();
    for component in Path::new(relative).components() {
        match component {
            std::path::Component::Normal(part) => out.push(part),
            std::path::Component::CurDir => {}
            _ => bail!(
                "the cask path `{relative}` leaves its directory (absolute or with `..`). The cask record is unsafe; report it to its maintainers"
            ),
        }
    }
    Ok(out)
}

/// Match one path segment against a glob segment (`*`, `?`, `[..]`).
pub(crate) fn segment_matches(pattern: &[char], name: &[char]) -> bool {
    match pattern.first() {
        None => name.is_empty(),
        Some('*') => (0..=name.len()).any(|skip| segment_matches(&pattern[1..], &name[skip..])),
        Some('?') => !name.is_empty() && segment_matches(&pattern[1..], &name[1..]),
        Some('[') => {
            let Some(end) = pattern.iter().position(|ch| *ch == ']') else {
                return false;
            };
            !name.is_empty()
                && pattern[1..end].contains(&name[0])
                && segment_matches(&pattern[end + 1..], &name[1..])
        }
        Some(ch) => name.first() == Some(ch) && segment_matches(&pattern[1..], &name[1..]),
    }
}

/// Expand `*`, `?`, `[..]` and `{a,b}` in an absolute path, like Ruby's
/// `Pathname.glob` for the patterns casks use. A path without glob
/// characters is returned when it exists (even as a broken symlink).
pub fn glob(pattern: &str) -> Vec<PathBuf> {
    if let (Some(open), Some(close)) = (pattern.find('{'), pattern.find('}'))
        && open < close
    {
        return pattern[open + 1..close]
            .split(',')
            .flat_map(|choice| {
                glob(&format!(
                    "{}{choice}{}",
                    &pattern[..open],
                    &pattern[close + 1..]
                ))
            })
            .collect();
    }
    let mut out = Vec::new();
    let mut frontier = vec![PathBuf::from("/")];
    let segments: Vec<&str> = pattern
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect();
    for (index, segment) in segments.iter().enumerate() {
        let last = index + 1 == segments.len();
        let mut next = Vec::new();
        for base in frontier {
            if segment.contains(['*', '?', '[']) {
                let wanted: Vec<char> = segment.chars().collect();
                let Ok(entries) = std::fs::read_dir(&base) else {
                    continue;
                };
                let mut matches: Vec<PathBuf> = entries
                    .flatten()
                    .filter(|entry| {
                        let name: Vec<char> = entry.file_name().to_string_lossy().chars().collect();
                        (name.first() != Some(&'.') || wanted.first() == Some(&'.'))
                            && segment_matches(&wanted, &name)
                    })
                    .map(|entry| entry.path())
                    .collect();
                matches.sort();
                next.extend(matches);
            } else {
                next.push(base.join(segment));
            }
        }
        frontier = next;
        if last {
            out.extend(
                frontier
                    .drain(..)
                    .filter(|path| path.symlink_metadata().is_ok()),
            );
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inside_and_glob() {
        assert_eq!(
            inside(Path::new("/r"), "a/./b").unwrap(),
            Path::new("/r/a/b")
        );
        assert!(inside(Path::new("/r"), "../x").is_err());
        assert!(inside(Path::new("/r"), "/etc").is_err());
        let dir = tempfile::tempdir().unwrap();
        for name in ["com.x.plist", "com.x.sfl2", "com.y.plist", ".hidden"] {
            std::fs::write(dir.path().join(name), b"").unwrap();
        }
        let base = dir.path().to_string_lossy();
        let found = glob(&format!("{base}/com.x.*"));
        assert_eq!(found.len(), 2);
        assert_eq!(glob(&format!("{base}/com.{{x,y}}.plist")).len(), 2);
        assert_eq!(glob(&format!("{base}/*")).len(), 3);
        assert_eq!(glob(&format!("{base}/missing")).len(), 0);
    }

    #[test]
    fn cask_opts_split_and_apply() {
        assert_eq!(
            shell_split(r#"--appdir="/My Apps" --fontdir=~/F 'a b'\ c"#),
            ["--appdir=/My Apps", "--fontdir=~/F", "a b c"]
        );
        let home = Path::new("/H");
        let mut options = CaskOptions::default();
        let mut layer = Map::new();
        assert!(apply_flag("--fontdir", Some("~/F"), &mut layer, &mut options, home).unwrap());
        assert!(
            apply_flag(
                "--input-methoddir",
                Some("/I"),
                &mut layer,
                &mut options,
                home
            )
            .unwrap()
        );
        assert!(apply_flag("--language", Some("de,en"), &mut layer, &mut options, home).unwrap());
        assert!(apply_flag("--no-binaries", None, &mut layer, &mut options, home).unwrap());
        assert!(!apply_flag("--bogus", None, &mut layer, &mut options, home).unwrap());
        assert!(apply_flag("--appdir", Some(""), &mut layer, &mut options, home).is_err());
        assert_eq!(layer["fontdir"], "/H/F");
        assert_eq!(layer["input_methoddir"], "/I");
        assert!(!options.binaries);
    }

    #[test]
    fn config_precedence_and_json_shape() {
        let home = Path::new("/H");
        let mut options = CaskOptions::default();
        options.env.insert("appdir".into(), "/EnvApps".into());
        let config = CaskConfig::for_install(home, None, &options);
        assert_eq!(config.dir("appdir"), Path::new("/EnvApps"));
        let fonts = if cfg!(target_os = "macos") {
            "/H/Library/Fonts"
        } else {
            "/H/.local/share/fonts"
        };
        assert_eq!(config.dir("fontdir"), Path::new(fonts));
        let mut saved = config.clone();
        saved.explicit.insert("appdir".into(), "/Saved".into());
        let again = CaskConfig::for_install(home, Some(&saved), &CaskOptions::default());
        assert_eq!(again.dir("appdir"), Path::new("/Saved"));
        let json = again.to_json();
        let keys: Vec<&String> = json.as_object().unwrap().keys().collect();
        assert_eq!(keys, ["default", "env", "explicit"]);
        let first: Vec<&String> = json["default"]
            .as_object()
            .unwrap()
            .keys()
            .take(2)
            .collect();
        assert_eq!(first, ["appdir", "appimagedir"]);
        assert_eq!(CaskConfig::from_json(&json), again);
    }

    #[test]
    fn guard_refuses_real_locations() {
        assert!(guard(Path::new("/Applications/Firefox.app")).is_err());
        assert!(guard(&std::env::temp_dir().join("x")).is_ok());
    }
}
