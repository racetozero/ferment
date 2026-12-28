//! Records of Homebrew's internal JSON API (`internal/packages.<tag>.jws.json`).
//!
//! One file per bottle tag holds every core formula and cask, already resolved
//! for that platform. Only the fields ferment uses are typed; the rest stay
//! in the payload and are read on demand.

use serde::Deserialize;
use serde_json::Value;

/// One formula from the `formulae` object.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct FormulaRecord {
    pub desc: Option<String>,
    pub homepage: Option<String>,
    pub license: Option<Value>,
    pub stable_version: Option<String>,
    pub stable_url_args: Vec<Value>,
    pub stable_checksum: Option<String>,
    pub head_url_args: Vec<Value>,
    pub revision: u32,
    pub version_scheme: u32,
    pub compatibility_version: Option<u32>,
    pub bottle_rebuild: u32,
    pub bottle_cellar: Option<String>,
    pub bottle_tag: Option<String>,
    pub bottle_checksum: Option<String>,
    pub bottle_manifest_checksum: Option<String>,
    pub stable_dependencies: Vec<Value>,
    pub head_dependencies: Vec<Value>,
    pub stable_uses_from_macos: Vec<Value>,
    pub caveats: Option<String>,
    pub keg_only_args: Option<Vec<Value>>,
    pub conflicts: Vec<Value>,
    pub link_overwrite_paths: Vec<String>,
    pub post_install_steps: Vec<Value>,
    pub service_args: Option<Value>,
    pub service_run_args: Option<Value>,
    pub service_run_kwargs: Option<Value>,
    pub service_name_args: Option<Value>,
    pub deprecate_args: Option<Value>,
    pub disable_args: Option<Value>,
    pub pour_bottle_args: Option<Value>,
    pub aliases: Vec<String>,
    pub oldnames: Vec<String>,
    pub versioned_formulae: Vec<String>,
    pub executables: Vec<String>,
    pub ruby_source_checksum: Option<String>,
}

/// Dependency tags from `{"name": ":build"}` or `{"name": [":build", ":test"]}`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DepTags(pub u8);

impl DepTags {
    pub const BUILD: u8 = 1;
    pub const TEST: u8 = 2;
    pub const OPTIONAL: u8 = 4;
    pub const RECOMMENDED: u8 = 8;
    pub const NO_LINKAGE: u8 = 16;
    pub const IMPLICIT: u8 = 32;
    /// Added by ferment: a `uses_from_macos` dependency that this platform needs.
    pub const USES_FROM_MACOS: u8 = 64;

    pub fn has(self, bit: u8) -> bool {
        self.0 & bit != 0
    }

    /// Needed at run time: not build-only, test-only or optional.
    pub fn is_runtime(self) -> bool {
        self.0 & (Self::BUILD | Self::TEST | Self::OPTIONAL) == 0
    }

    fn from_tag(tag: &str) -> u8 {
        match tag {
            ":build" => Self::BUILD,
            ":test" => Self::TEST,
            ":optional" => Self::OPTIONAL,
            ":recommended" => Self::RECOMMENDED,
            ":no_linkage" => Self::NO_LINKAGE,
            ":implicit" => Self::IMPLICIT,
            _ => 0,
        }
    }
}

/// A named dependency, or a requirement such as `:macos` when the name starts
/// with a colon.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dependency {
    pub name: String,
    pub tags: DepTags,
}

/// Parse one `stable_dependencies` entry. Requirements (`:macos`, `:xcode`,
/// `:arch`) are returned too; callers skip names that start with `:`.
pub fn parse_dependency(value: &Value) -> Option<Dependency> {
    match value {
        Value::String(name) => Some(Dependency {
            name: name.clone(),
            tags: DepTags::default(),
        }),
        Value::Object(map) => {
            let (name, tags) = map.iter().next()?;
            let mut bits = 0;
            match tags {
                Value::String(tag) => bits |= DepTags::from_tag(tag),
                Value::Array(items) => {
                    for item in items {
                        if let Value::String(tag) = item {
                            bits |= DepTags::from_tag(tag);
                        }
                    }
                }
                _ => {}
            }
            Some(Dependency {
                name: name.clone(),
                tags: DepTags(bits),
            })
        }
        _ => None,
    }
}

/// Parse one `uses_from_macos` entry: `["name"]` or `["name", {":since": ":sonoma"}]`.
/// Returns the name, its tags, and the `:since` codename when present.
pub fn parse_uses_from_macos(value: &Value) -> Option<(String, DepTags, Option<String>)> {
    let items = value.as_array()?;
    let mut name = None;
    let mut tags = 0;
    let mut since = None;
    for item in items {
        match item {
            Value::String(text) if name.is_none() => name = Some(text.clone()),
            Value::Object(map) => {
                // The dependency itself may be `{"name": ":build"}`.
                for (key, value) in map {
                    if key == ":since" {
                        since = value.as_str().map(|s| s.trim_start_matches(':').to_owned());
                    } else if name.is_none() {
                        name = Some(key.clone());
                        if let Some(tag) = value.as_str() {
                            tags |= DepTags::from_tag(tag);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    Some((name?, DepTags(tags), since))
}

impl FormulaRecord {
    pub fn version(&self) -> &str {
        self.stable_version.as_deref().unwrap_or("")
    }

    /// `version` plus `_revision` when the revision is non-zero, e.g. `1.25.0_2`.
    pub fn pkg_version(&self) -> String {
        if self.revision > 0 {
            format!("{}_{}", self.version(), self.revision)
        } else {
            self.version().to_owned()
        }
    }

    pub fn dependencies(&self) -> impl Iterator<Item = Dependency> + '_ {
        self.stable_dependencies.iter().filter_map(parse_dependency)
    }

    pub fn is_keg_only(&self) -> bool {
        self.keg_only_args.is_some()
    }

    /// Text for `keg_only` reasons such as `:versioned_formula`.
    pub fn keg_only_reason(&self) -> Option<String> {
        let args = self.keg_only_args.as_ref()?;
        let reason = args.first().and_then(Value::as_str).unwrap_or("");
        let explanation = args.get(1).and_then(Value::as_str);
        if let Some(explanation) = explanation.filter(|text| !text.is_empty()) {
            return Some(explanation.trim().to_owned());
        }
        Some(match reason {
            ":provided_by_macos" => "macOS already provides this software".to_owned(),
            ":shadowed_by_macos" => "macOS provides similar software".to_owned(),
            ":versioned_formula" => "it is an alternate version of another formula".to_owned(),
            // Text can be escaped, to tell it from a symbol.
            other => other
                .strip_prefix('\\')
                .unwrap_or(other)
                .trim_start_matches(':')
                .to_owned(),
        })
    }

    pub fn is_deprecated(&self) -> bool {
        lifecycle(self.deprecate_args.as_ref(), self.disable_args.as_ref()).0
    }

    pub fn is_disabled(&self) -> bool {
        lifecycle(self.deprecate_args.as_ref(), self.disable_args.as_ref()).1
    }

    /// Keg-only after Homebrew's Linux rule: reasons about macOS do not apply there.
    pub fn is_keg_only_on(&self, platform: &crate::config::Platform) -> bool {
        let Some(args) = &self.keg_only_args else {
            return false;
        };
        if platform.is_macos() {
            return true;
        }
        !matches!(
            args.first().and_then(Value::as_str),
            Some(":provided_by_macos" | ":shadowed_by_macos")
        )
    }

    pub fn source_url(&self) -> Option<&str> {
        self.stable_url_args.first().and_then(Value::as_str)
    }

    pub fn license_text(&self) -> Option<String> {
        self.license.as_ref().map(license_to_string)
    }
}

/// A deprecation or disable date in the future means "not yet".
fn date_has_passed(date: Option<&str>) -> bool {
    let Some(date) = date else { return true };
    let today = jiff::Timestamp::now().strftime("%Y-%m-%d").to_string();
    date <= today.as_str()
}

/// `(deprecated, disabled)` with Homebrew's date rules (deprecate_disable/dsl.rb):
/// `deprecate!` takes effect on its date; `disable!` disables on its date and
/// deprecates before it, unless a `deprecate!` date is also given.
pub fn lifecycle(deprecate: Option<&Value>, disable: Option<&Value>) -> (bool, bool) {
    let date = |args: &Value| args.get(":date").and_then(Value::as_str).map(str::to_owned);
    let disabled = disable.is_some_and(|args| date_has_passed(date(args).as_deref()));
    if disabled {
        return (false, true);
    }
    let deprecated = match deprecate {
        Some(args) => date_has_passed(date(args).as_deref()),
        None => disable.is_some(),
    };
    (deprecated, false)
}

/// Replace the API's path placeholders in a record string, as brew's
/// `deep_remove_placeholders` does, and drop the `\` escape of strings
/// that start with `:` or `\`.
pub fn expand_placeholders(text: &str, paths: &crate::config::Paths) -> String {
    let text = text.strip_prefix('\\').unwrap_or(text);
    if !text.contains('$') {
        return text.to_owned();
    }
    let home = std::env::var("HOME").unwrap_or_default();
    text.replace("$HOMEBREW_PREFIX", &paths.prefix.to_string_lossy())
        .replace("$HOMEBREW_CELLAR", &paths.cellar.to_string_lossy())
        .replace("/$HOME", &home)
}

/// Render the SPDX-like license value Homebrew stores.
pub fn license_to_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Object(map) => {
            let (key, items) = match map.iter().next() {
                Some(entry) => entry,
                None => return String::new(),
            };
            let joiner = if key == ":any_of" { " or " } else { " and " };
            match items {
                Value::Array(list) => list
                    .iter()
                    .map(license_to_string)
                    .collect::<Vec<_>>()
                    .join(joiner),
                other => license_to_string(other),
            }
        }
        Value::Array(list) => list
            .iter()
            .map(license_to_string)
            .collect::<Vec<_>>()
            .join(" and "),
        _ => String::new(),
    }
}

/// One cask from the `casks` object.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
pub struct CaskRecord {
    pub names: Vec<String>,
    pub desc: Option<String>,
    pub homepage: Option<String>,
    pub version: Option<String>,
    pub sha256: Option<String>,
    pub url_args: Vec<Value>,
    pub url_kwargs: Option<Value>,
    pub raw_artifacts: Vec<Value>,
    pub depends_on_args: Option<Value>,
    pub conflicts_with_args: Option<Value>,
    pub container_args: Option<Value>,
    pub raw_caveats: Option<String>,
    pub caveats_rosetta: Option<Value>,
    pub auto_updates: Option<bool>,
    pub deprecate_args: Option<Value>,
    pub disable_args: Option<Value>,
    pub language_variations: Vec<Value>,
    pub languages: Vec<String>,
    pub renames: Vec<Value>,
    pub tap_string: Option<String>,
    pub ruby_source_path: Option<String>,
    pub ruby_source_checksum: Option<Value>,
}

impl CaskRecord {
    pub fn version(&self) -> &str {
        self.version.as_deref().unwrap_or("latest")
    }

    pub fn url(&self) -> Option<&str> {
        self.url_args.first().and_then(Value::as_str)
    }

    pub fn is_deprecated(&self) -> bool {
        lifecycle(self.deprecate_args.as_ref(), self.disable_args.as_ref()).0
    }

    pub fn is_disabled(&self) -> bool {
        lifecycle(self.deprecate_args.as_ref(), self.disable_args.as_ref()).1
    }

    /// `sha256 :no_check` casks have no checksum to verify.
    pub fn checksum(&self) -> Option<&str> {
        self.sha256.as_deref().filter(|sha| *sha != ":no_check")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn dependency_tags_parse_strings_and_lists() {
        let dep = parse_dependency(&json!({"pkgconf": ":build"})).unwrap();
        assert_eq!(dep.name, "pkgconf");
        assert!(!dep.tags.is_runtime());
        let dep = parse_dependency(&json!({"x": [":build", ":test"]})).unwrap();
        assert!(dep.tags.has(DepTags::TEST));
        let dep = parse_dependency(&json!("openssl@3")).unwrap();
        assert!(dep.tags.is_runtime());
    }

    #[test]
    fn uses_from_macos_reads_since() {
        let (name, _, since) =
            parse_uses_from_macos(&json!(["expat", {":since": ":sequoia"}])).unwrap();
        assert_eq!(name, "expat");
        assert_eq!(since.as_deref(), Some("sequoia"));
    }

    #[test]
    fn license_renders_any_of() {
        assert_eq!(
            license_to_string(&json!({":any_of": ["MIT", "Apache-2.0"]})),
            "MIT or Apache-2.0"
        );
    }
}
