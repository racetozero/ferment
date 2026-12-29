//! brew-compatible `info --json=v2` objects, built from the internal API
//! records and the installed kegs, with brew's key order (`Formula#to_hash`,
//! `Cask#to_h`).

use super::installed::{InstalledCask, Rack};
use crate::config::{Config, Paths};
use crate::index::{FormulaId, Index};
use serde_json::{Map, Value, json};

/// Decode an API string: `":sym"` is a symbol (returned without the colon),
/// `"\\x"` is the literal `x`.
fn unsymbol(text: &str) -> &str {
    text.strip_prefix(':')
        .or_else(|| text.strip_prefix('\\'))
        .unwrap_or(text)
}

/// Decode every string and key of an API value (symbols lose their colon).
fn decode(value: &Value) -> Value {
    match value {
        Value::String(text) => Value::String(unsymbol(text).to_owned()),
        Value::Array(items) => Value::Array(items.iter().map(decode).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (unsymbol(key).to_owned(), decode(value)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Replace `$HOMEBREW_PREFIX`, `$HOMEBREW_CELLAR` and `/$HOME` in every
/// string, as brew does when it loads a record.
fn expand(value: &Value, paths: &Paths) -> Value {
    match value {
        Value::String(text) => Value::String(crate::api::expand_placeholders(text, paths)),
        Value::Array(items) => Value::Array(items.iter().map(|item| expand(item, paths)).collect()),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), expand(value, paths)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// brew's `SPDX.license_expression_to_string`.
pub fn license_string(value: &Value, bracket: bool) -> String {
    match value {
        Value::String(text) => text.strip_prefix(':').map_or_else(
            || text.clone(),
            |symbol| format!("LicenseRef-Homebrew-{}", symbol.replace('_', "-")),
        ),
        Value::Object(map) if map.len() == 1 => {
            let (key, inner) = map.iter().next().expect("one entry");
            let (expressions, operator) = if key.starts_with(':') {
                let parts: Vec<String> = inner
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .map(|item| license_string(item, true))
                            .collect()
                    })
                    .unwrap_or_default();
                (parts, if key == ":any_of" { " OR " } else { " AND " })
            } else {
                let exception = inner.get(":with").and_then(Value::as_str).unwrap_or("");
                (vec![format!("{key} WITH {exception}")], " AND ")
            };
            let joined = expressions.join(operator);
            if bracket {
                format!("({joined})")
            } else {
                joined
            }
        }
        Value::Object(map) => map
            .iter()
            .map(|(key, inner)| {
                let single: Map<String, Value> =
                    [(key.clone(), inner.clone())].into_iter().collect();
                license_string(&Value::Object(single), true)
            })
            .collect::<Vec<_>>()
            .join(" AND "),
        _ => String::new(),
    }
}

/// brew's deprecation and disable state (`DeprecateDisable::DSL`).
#[derive(Debug, Default, Clone)]
pub struct Lifecycle {
    pub deprecated: bool,
    pub deprecation_date: Option<String>,
    pub deprecation_reason: Option<String>,
    pub deprecation_replacement_formula: Option<String>,
    pub deprecation_replacement_cask: Option<String>,
    pub deprecate_args: Value,
    pub disabled: bool,
    pub disable_date: Option<String>,
    pub disable_reason: Option<String>,
    pub disable_replacement_formula: Option<String>,
    pub disable_replacement_cask: Option<String>,
    pub disable_args: Value,
}

impl Lifecycle {
    pub fn from_record(record: &Value) -> Lifecycle {
        let mut state = Lifecycle {
            deprecate_args: Value::Null,
            disable_args: Value::Null,
            ..Lifecycle::default()
        };
        let today = super::term::local_date();
        let field = |args: &Value, key: &str| {
            args.get(key)
                .and_then(Value::as_str)
                .map(|text| unsymbol(text).to_owned())
        };
        let stanza = |args: &Value| {
            json!({
                "date": field(args, ":date"),
                "because": field(args, ":because"),
                "replacement_formula": field(args, ":replacement_formula"),
                "replacement_cask": field(args, ":replacement_cask"),
            })
        };
        if let Some(args) = record.get("deprecate_args").filter(|args| args.is_object()) {
            state.deprecate_args = stanza(args);
            state.deprecation_date = field(args, ":date");
            if state
                .deprecation_date
                .as_deref()
                .is_none_or(|date| date <= today.as_str())
            {
                state.deprecated = true;
                state.deprecation_reason = field(args, ":because");
                state.deprecation_replacement_formula = field(args, ":replacement_formula");
                state.deprecation_replacement_cask = field(args, ":replacement_cask");
            }
        }
        if let Some(args) = record.get("disable_args").filter(|args| args.is_object()) {
            state.disable_args = stanza(args);
            state.disable_date = field(args, ":date");
            if state
                .disable_date
                .as_deref()
                .is_some_and(|date| date > today.as_str())
            {
                if state.deprecation_date.is_none() {
                    state.deprecated = true;
                    state.deprecation_reason = field(args, ":because");
                    state.deprecation_replacement_formula = field(args, ":replacement_formula");
                    state.deprecation_replacement_cask = field(args, ":replacement_cask");
                }
            } else {
                state.disabled = true;
                state.disable_reason = field(args, ":because");
                state.disable_replacement_formula = field(args, ":replacement_formula");
                state.disable_replacement_cask = field(args, ":replacement_cask");
            }
        }
        state
    }

    fn insert(&self, object: &mut Map<String, Value>) {
        object.insert("deprecated".into(), self.deprecated.into());
        object.insert(
            "deprecation_date".into(),
            self.deprecation_date.clone().into(),
        );
        object.insert(
            "deprecation_reason".into(),
            self.deprecation_reason.clone().into(),
        );
        object.insert(
            "deprecation_replacement_formula".into(),
            self.deprecation_replacement_formula.clone().into(),
        );
        object.insert(
            "deprecation_replacement_cask".into(),
            self.deprecation_replacement_cask.clone().into(),
        );
        object.insert("deprecate_args".into(), self.deprecate_args.clone());
        object.insert("disabled".into(), self.disabled.into());
        object.insert("disable_date".into(), self.disable_date.clone().into());
        object.insert("disable_reason".into(), self.disable_reason.clone().into());
        object.insert(
            "disable_replacement_formula".into(),
            self.disable_replacement_formula.clone().into(),
        );
        object.insert(
            "disable_replacement_cask".into(),
            self.disable_replacement_cask.clone().into(),
        );
        object.insert("disable_args".into(), self.disable_args.clone());
    }
}

/// A dependency entry of a record with its tags (`build`, `test`, ...) and,
/// for `uses_from_macos`, its bounds.
struct DeclaredDep {
    name: String,
    tags: Vec<String>,
    uses_from_macos: Option<Value>,
}

impl PartialEq for DeclaredDep {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name
            && self.tags == other.tags
            && self.uses_from_macos == other.uses_from_macos
    }
}

/// A requirement such as `:macos` or `{":xcode": ["26.0", ":build"]}`.
#[derive(PartialEq)]
struct Requirement {
    name: String,
    version: Option<String>,
    contexts: Vec<String>,
}

fn macos_version_number(codename: &str) -> Option<String> {
    crate::config::MACOS_CODENAMES
        .iter()
        .find(|(_, name)| *name == codename)
        .map(|(version, _)| {
            if *version >= 11 {
                version.to_string()
            } else {
                format!("10.{}", version + 5)
            }
        })
}

/// Split `stable_dependencies`-style entries into dependencies and requirements.
fn declared(
    deps: Option<&Value>,
    uses_from_macos: Option<&Value>,
) -> (Vec<DeclaredDep>, Vec<Requirement>) {
    let mut out = Vec::new();
    let mut requirements = Vec::new();
    for entry in deps.and_then(Value::as_array).into_iter().flatten() {
        match entry {
            Value::String(name) if name.starts_with(':') => {
                requirements.push(Requirement {
                    name: unsymbol(name).to_owned(),
                    version: None,
                    contexts: Vec::new(),
                });
            }
            Value::String(name) => out.push(DeclaredDep {
                name: name.clone(),
                tags: Vec::new(),
                uses_from_macos: None,
            }),
            Value::Object(map) => {
                let Some((name, tags)) = map.iter().next() else {
                    continue;
                };
                let mut list: Vec<String> = match tags {
                    Value::String(tag) => vec![tag.clone()],
                    Value::Array(items) => items
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect(),
                    _ => Vec::new(),
                };
                if let Some(requirement) = name.strip_prefix(':') {
                    let mut version = None;
                    let mut contexts = Vec::new();
                    for item in list.drain(..) {
                        if let Some(symbol) = item.strip_prefix(':') {
                            match requirement {
                                "macos" | "maximum_macos" if version.is_none() => {
                                    version = macos_version_number(symbol)
                                        .or_else(|| Some(symbol.to_owned()));
                                }
                                "arch" if version.is_none() => version = Some(symbol.to_owned()),
                                _ => contexts.push(symbol.to_owned()),
                            }
                        } else if version.is_none() {
                            version = Some(item);
                        }
                    }
                    requirements.push(Requirement {
                        name: requirement.to_owned(),
                        version,
                        contexts,
                    });
                } else {
                    let tags = list.iter().map(|tag| unsymbol(tag).to_owned()).collect();
                    out.push(DeclaredDep {
                        name: name.clone(),
                        tags,
                        uses_from_macos: None,
                    });
                }
            }
            _ => {}
        }
    }
    for entry in uses_from_macos
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(items) = entry.as_array() else {
            continue;
        };
        let mut name = None;
        let mut tags = Vec::new();
        let mut bounds = Map::new();
        for item in items {
            match item {
                Value::String(text) if name.is_none() => name = Some(text.clone()),
                Value::Object(map) => {
                    for (key, value) in map {
                        if let Some(bound) = key.strip_prefix(':') {
                            bounds.insert(bound.to_owned(), decode(value));
                        } else if name.is_none() {
                            name = Some(key.clone());
                            match value {
                                Value::String(tag) => tags.push(unsymbol(tag).to_owned()),
                                Value::Array(list) => {
                                    tags.extend(
                                        list.iter()
                                            .filter_map(Value::as_str)
                                            .map(|tag| unsymbol(tag).to_owned()),
                                    );
                                }
                                _ => {}
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some(name) = name {
            out.push(DeclaredDep {
                name,
                tags,
                uses_from_macos: Some(Value::Object(bounds)),
            });
        }
    }
    (out, requirements)
}

fn dependency_keys(deps: &[DeclaredDep], object: &mut Map<String, Value>) {
    let names = |filter: &dyn Fn(&DeclaredDep) -> bool| -> Value {
        let mut list: Vec<String> = Vec::new();
        for dep in deps
            .iter()
            .filter(|dep| dep.uses_from_macos.is_none())
            .filter(|dep| filter(dep))
        {
            if !list.contains(&dep.name) {
                list.push(dep.name.clone());
            }
        }
        list.into()
    };
    let has = |dep: &DeclaredDep, tag: &str| dep.tags.iter().any(|known| known == tag);
    object.insert("build_dependencies".into(), names(&|dep| has(dep, "build")));
    object.insert(
        "dependencies".into(),
        names(&|dep| {
            !has(dep, "optional")
                && !has(dep, "recommended")
                && !has(dep, "build")
                && !has(dep, "test")
        }),
    );
    object.insert("test_dependencies".into(), names(&|dep| has(dep, "test")));
    object.insert(
        "recommended_dependencies".into(),
        names(&|dep| has(dep, "recommended")),
    );
    object.insert(
        "optional_dependencies".into(),
        names(&|dep| has(dep, "optional")),
    );
    object.insert(
        "no_linkage_dependencies".into(),
        names(&|dep| has(dep, "no_linkage")),
    );
    let mut seen: Vec<&DeclaredDep> = Vec::new();
    for dep in deps.iter().filter(|dep| dep.uses_from_macos.is_some()) {
        if !seen.contains(&dep) {
            seen.push(dep);
        }
    }
    let uses: Vec<Value> = seen
        .iter()
        .map(|dep| match dep.tags.as_slice() {
            [] => Value::String(dep.name.clone()),
            [one] => json!({ dep.name.clone(): one }),
            many => json!({ dep.name.clone(): many }),
        })
        .collect();
    object.insert("uses_from_macos".into(), uses.into());
    let bounds: Vec<Value> = seen
        .iter()
        .map(|dep| dep.uses_from_macos.clone().unwrap_or_default())
        .collect();
    object.insert("uses_from_macos_bounds".into(), bounds.into());
}

/// `Formula/<shard>/<name>.rb`: `lib` for names starting with `lib`, else
/// the first character.
fn ruby_source_path(name: &str) -> String {
    let shard = if name.starts_with("lib") {
        "lib".to_owned()
    } else {
        name.chars().next().map(String::from).unwrap_or_default()
    };
    format!("Formula/{shard}/{name}.rb")
}

/// brew's `Homebrew::Service#to_hash` for a record's service fields.
fn service(record: &Value, paths: &Paths) -> Value {
    let run = match record.get("service_run_args").and_then(Value::as_array) {
        Some(args) if !args.is_empty() => match args.as_slice() {
            [Value::Array(argv)] => Value::Array(argv.clone()),
            [single] => single.clone(),
            many => Value::Array(many.to_vec()),
        },
        // `run macos: [...], linux: [...]` stays a hash, as brew prints it.
        _ => record
            .get("service_run_kwargs")
            .filter(|kwargs| kwargs.is_object())
            .cloned()
            .unwrap_or(Value::Null),
    };
    let mut values: Map<String, Value> = Map::new();
    for pair in record
        .get("service_args")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some([key, value]) = pair.as_array().map(Vec::as_slice) else {
            continue;
        };
        let Some(key) = key.as_str() else { continue };
        values.insert(unsymbol(key).to_owned(), value.clone());
    }
    let name = record
        .get("service_name_args")
        .filter(|names| names.is_object())
        .map(decode);
    if run.is_null() {
        return match name {
            Some(name) => json!({ "name": name }),
            None => Value::Null,
        };
    }
    let mut out = Map::new();
    if let Some(name) = name {
        out.insert("name".into(), name);
    }
    out.insert("run".into(), expand(&decode(&run), paths));
    let run_type = values
        .get("run_type")
        .map_or_else(|| Value::String("immediate".into()), decode);
    out.insert("run_type".into(), run_type);
    for key in [
        "interval",
        "cron",
        "keep_alive",
        "launch_only_once",
        "require_root",
        "environment_variables",
        "working_dir",
        "root_dir",
        "input_path",
        "log_path",
        "error_log_path",
        "restart_delay",
        "throttle_interval",
        "stop_timeout",
        "nice",
        "process_type",
        "macos_legacy_timers",
        "sockets",
    ] {
        let Some(value) = values.get(key) else {
            continue;
        };
        let value = match (key, value) {
            ("keep_alive", Value::Bool(always)) => json!({ "always": always }),
            ("sockets", Value::String(text)) => Value::String(text.clone()),
            _ => expand(&decode(value), paths),
        };
        let blank = match &value {
            Value::Null | Value::Bool(false) => true,
            Value::String(text) => text.is_empty(),
            Value::Array(items) => items.is_empty(),
            Value::Object(map) => map.is_empty(),
            Value::Number(_) => false,
            Value::Bool(true) => false,
        };
        if !blank {
            out.insert(key.into(), value);
        }
    }
    Value::Object(out)
}

/// The `installed` entries of a formula: one per keg, oldest first.
fn installed_kegs(rack: &Rack) -> Vec<Value> {
    rack.kegs
        .iter()
        .map(|keg| {
            let receipt: Value = std::fs::read(keg.receipt_path())
                .ok()
                .and_then(|bytes| serde_json::from_slice(&bytes).ok())
                .unwrap_or(Value::Null);
            let sbom = keg.path.join("sbom.spdx.json");
            json!({
                "sbom": sbom.is_file().then(|| sbom.display().to_string()),
                "version": keg.version,
                "used_options": receipt.get("used_options").cloned().unwrap_or_else(|| json!([])),
                "built_as_bottle": receipt.get("built_as_bottle").cloned().unwrap_or(Value::Null),
                "poured_from_bottle": receipt.get("poured_from_bottle").cloned().unwrap_or(Value::Bool(false)),
                "time": receipt.get("time").cloned().unwrap_or(Value::Null),
                "runtime_dependencies": receipt.get("runtime_dependencies").cloned().unwrap_or(Value::Null),
                "installed_on_request": receipt.get("installed_on_request").cloned().unwrap_or(Value::Bool(false)),
            })
        })
        .collect()
}

/// brew's `Formula#to_hash` for a core formula, installed as `rack`
/// ([`super::installed::core_rack`]).
pub fn formula(
    config: &Config,
    index: &Index,
    id: FormulaId,
    rack: Option<&Rack>,
) -> anyhow::Result<Value> {
    let bytes = index.formula_json(id)?;
    let record: Value = serde_json::from_slice(&bytes)?;
    let name = index.formula_name(id);
    let outdated =
        rack.is_some_and(|rack| !crate::outdated::outdated_kegs(index, rack, id).is_empty());
    Ok(formula_object(
        config,
        &record,
        &Origin {
            name,
            full_name: name,
            tap: "homebrew/core",
            tap_git_head: Some(index.meta.formula_tap_git_head.clone()),
            ruby_source_path: ruby_source_path(name),
            outdated,
            rack,
        },
    ))
}

/// The `info --json=v2` object of a third-party tap formula from the record
/// that `ferment-rb` evaluated.
pub fn tap_formula(config: &Config, formula: &crate::tap::TapFormula) -> Value {
    let full_name = format!("{}/{}", formula.tap.full(), formula.name);
    let tap_dir = formula.tap.path(&config.paths);
    let pkg_version = {
        let version = formula
            .record
            .get("stable_version")
            .and_then(Value::as_str)
            .unwrap_or("");
        match formula.record.get("revision").and_then(Value::as_u64) {
            Some(revision) if revision > 0 => format!("{version}_{revision}"),
            _ => version.to_owned(),
        }
    };
    let tap = formula.tap.full();
    let rack =
        Rack::read(&config.paths, &formula.name).filter(|rack| rack.tap() == Some(tap.as_str()));
    let outdated = rack
        .as_ref()
        .is_some_and(|rack| !rack.kegs.iter().any(|keg| keg.version == pkg_version));
    formula_object(
        config,
        &formula.record,
        &Origin {
            name: &formula.name,
            full_name: &full_name,
            tap: &tap,
            tap_git_head: crate::tap::git_head(&tap_dir),
            ruby_source_path: formula
                .file
                .strip_prefix(&tap_dir)
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
            outdated,
            rack: rack.as_ref(),
        },
    )
}

/// What a formula's `info --json=v2` object needs beyond its record.
struct Origin<'a> {
    name: &'a str,
    full_name: &'a str,
    tap: &'a str,
    tap_git_head: Option<String>,
    ruby_source_path: String,
    outdated: bool,
    /// The installed kegs that came from `tap`.
    rack: Option<&'a Rack>,
}

fn formula_object(config: &Config, record: &Value, origin: &Origin<'_>) -> Value {
    let paths = &config.paths;
    let name = origin.name;
    let get = |key: &str| record.get(key);
    let strings = |key: &str| -> Value {
        get(key).and_then(Value::as_array).map_or_else(
            || json!([]),
            |items| Value::Array(items.iter().map(decode).collect()),
        )
    };
    let mut object = Map::new();
    object.insert("name".into(), name.into());
    object.insert("full_name".into(), origin.full_name.into());
    object.insert("tap".into(), origin.tap.into());
    object.insert("oldnames".into(), strings("oldnames"));
    let mut aliases: Vec<String> = get("aliases")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    aliases.sort();
    object.insert("aliases".into(), aliases.into());
    object.insert("versioned_formulae".into(), strings("versioned_formulae"));
    object.insert("desc".into(), get("desc").cloned().unwrap_or(Value::Null));
    object.insert(
        "license".into(),
        get("license").map_or(Value::Null, |license| license_string(license, false).into()),
    );
    object.insert(
        "homepage".into(),
        get("homepage").cloned().unwrap_or(Value::Null),
    );
    let head_args = get("head_url_args")
        .and_then(Value::as_array)
        .filter(|args| !args.is_empty());
    let stable_args = get("stable_url_args")
        .and_then(Value::as_array)
        .filter(|args| !args.is_empty());
    // Tap records carry brew's whole `bottle do` block as `bottle_spec`.
    let has_bottle = get("bottle_checksum").is_some() || get("bottle_spec").is_some();
    object.insert(
        "versions".into(),
        json!({
            "stable": get("stable_version"),
            "head": head_args.map(|_| get("head_version").and_then(Value::as_str).unwrap_or("HEAD")),
            "bottle": has_bottle,
        }),
    );
    let spec = |args: &[Value], key: &str| {
        args.get(1)
            .and_then(|specs| specs.get(key))
            .cloned()
            .unwrap_or(Value::Null)
    };
    let using = |args: &[Value]| {
        args.get(1)
            .and_then(|specs| specs.get(":using"))
            .and_then(Value::as_str)
            .filter(|using| using.starts_with(':'))
            .map(|using| unsymbol(using).to_owned())
    };
    let mut urls = Map::new();
    if let Some(args) = stable_args {
        urls.insert(
            "stable".into(),
            json!({
                "url": args.first().and_then(Value::as_str).map(|url| url.strip_prefix('\\').unwrap_or(url)),
                "tag": spec(args, ":tag"),
                "revision": spec(args, ":revision"),
                "using": using(args),
                "checksum": get("stable_checksum"),
            }),
        );
    }
    if let Some(args) = head_args {
        urls.insert("head".into(), json!({ "url": args.first().and_then(Value::as_str).map(|url| url.strip_prefix('\\').unwrap_or(url)), "branch": spec(args, ":branch"), "using": using(args) }));
    }
    object.insert("urls".into(), Value::Object(urls));
    // Inline (`DATA`) patches cannot be loaded from the API, so brew lists
    // none for core formulae; a tap formula file has them.
    let from_api = origin.tap == "homebrew/core";
    let patches: Vec<Value> = get("stable_patches")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|patch| !from_api || patch.get("data").is_none())
        .map(|patch| {
            let mut out = Map::new();
            out.insert(
                "strip".into(),
                patch.get("strip").cloned().unwrap_or_else(|| "p1".into()),
            );
            if let Some(url) = patch.get("url") {
                out.insert("url".into(), url.clone());
                out.insert(
                    "sha256".into(),
                    patch.get("sha256").cloned().unwrap_or(Value::Null),
                );
                for key in ["apply", "directory", "type"] {
                    if let Some(value) = patch.get(key) {
                        out.insert(key.into(), value.clone());
                    }
                }
            } else if let Some(file) = patch.get("file") {
                out.insert("file".into(), file.clone());
                if let Some(kind) = patch.get("type") {
                    out.insert("type".into(), kind.clone());
                }
            } else {
                out.insert("data".into(), true.into());
            }
            if let Some(resolves) = patch.get("resolves") {
                out.insert("resolves".into(), resolves.clone());
            }
            Value::Object(out)
        })
        .collect();
    object.insert("patches".into(), patches.into());
    object.insert(
        "local_patch_checksums".into(),
        get("local_patch_checksums")
            .cloned()
            .unwrap_or_else(|| json!({})),
    );
    object.insert(
        "revision".into(),
        get("revision").cloned().unwrap_or_else(|| 0.into()),
    );
    object.insert(
        "version_scheme".into(),
        get("version_scheme").cloned().unwrap_or_else(|| 0.into()),
    );
    object.insert(
        "compatibility_version".into(),
        get("compatibility_version").cloned().unwrap_or(Value::Null),
    );
    let no_autobump = get("no_autobump_args").filter(|args| args.is_object());
    object.insert("autobump".into(), no_autobump.is_none().into());
    object.insert(
        "no_autobump_message".into(),
        no_autobump
            .and_then(|args| args.get(":because"))
            .and_then(Value::as_str)
            .map(|text| unsymbol(text).to_owned())
            .into(),
    );
    object.insert(
        "skip_livecheck".into(),
        get("skip_livecheck").cloned().unwrap_or(Value::Bool(false)),
    );
    let mut bottle = Map::new();
    if let (Some(spec), Some(_)) = (get("bottle_spec"), stable_args) {
        bottle.insert("stable".into(), spec.clone());
    } else if let (Some(checksum), Some(_)) =
        (get("bottle_checksum").and_then(Value::as_str), stable_args)
    {
        let platform_tag = config.platform.bottle_tag();
        let tag = get("bottle_tag")
            .and_then(Value::as_str)
            .map_or(platform_tag, |tag| unsymbol(tag).to_owned());
        let cellar = get("bottle_cellar")
            .and_then(Value::as_str)
            .unwrap_or(":any_skip_relocation");
        let cellar =
            crate::api::expand_placeholders(cellar.strip_prefix('\\').unwrap_or(cellar), paths);
        let mut files = Map::new();
        files.insert(
            tag,
            json!({ "cellar": cellar, "url": super::cache::bottle_url(name, checksum), "sha256": checksum }),
        );
        bottle.insert(
            "stable".into(),
            json!({
                "rebuild": get("bottle_rebuild").cloned().unwrap_or_else(|| 0.into()),
                "root_url": super::cache::bottle_domain(),
                "files": files,
            }),
        );
    }
    object.insert("bottle".into(), Value::Object(bottle));
    object.insert(
        "pour_bottle_only_if".into(),
        get("pour_bottle_args")
            .and_then(|args| args.get(":only_if"))
            .and_then(Value::as_str)
            .map(|text| unsymbol(text).to_owned())
            .into(),
    );
    let keg_only_args = get("keg_only_args")
        .and_then(Value::as_array)
        .filter(|args| !args.is_empty());
    let keg_only = keg_only_args.is_some_and(|args| {
        config.platform.is_macos()
            || !matches!(
                args.first().and_then(Value::as_str),
                Some(":provided_by_macos" | ":shadowed_by_macos")
            )
    });
    object.insert("keg_only".into(), keg_only.into());
    object.insert(
        "keg_only_reason".into(),
        keg_only_args.map_or(Value::Null, |args| {
            let reason = args.first().and_then(Value::as_str).unwrap_or("");
            let reason = reason.strip_prefix('\\').unwrap_or(reason);
            json!({ "reason": reason, "explanation": args.get(1).and_then(Value::as_str).unwrap_or("") })
        }),
    );
    object.insert(
        "options".into(),
        get("options").cloned().unwrap_or_else(|| json!([])),
    );
    // A head-only formula has no stable spec, so no stable dependencies.
    let (stable_deps, stable_reqs) = if stable_args.is_some() {
        declared(get("stable_dependencies"), get("stable_uses_from_macos"))
    } else {
        (Vec::new(), Vec::new())
    };
    dependency_keys(&stable_deps, &mut object);
    let (head_deps, head_reqs) = if head_args.is_some() {
        declared(get("head_dependencies"), get("head_uses_from_macos"))
    } else {
        (Vec::new(), Vec::new())
    };
    let mut requirements: Vec<(Requirement, Vec<&str>)> = Vec::new();
    for (list, spec_name) in [(stable_reqs, "stable"), (head_reqs, "head")] {
        for requirement in list {
            match requirements
                .iter_mut()
                .find(|(known, _)| *known == requirement)
            {
                Some((_, specs)) => specs.push(spec_name),
                None => requirements.push((requirement, vec![spec_name])),
            }
        }
    }
    let requirements: Vec<Value> = requirements
        .into_iter()
        .map(|(requirement, specs)| {
            json!({
                "name": requirement.name,
                "cask": null,
                "download": null,
                "version": requirement.version,
                "contexts": requirement.contexts,
                "specs": specs,
            })
        })
        .collect();
    object.insert("requirements".into(), requirements.into());
    let conflicts = get("conflicts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    object.insert(
        "conflicts_with".into(),
        conflicts
            .iter()
            .filter_map(|conflict| conflict.get(0).cloned())
            .collect::<Vec<_>>()
            .into(),
    );
    object.insert(
        "conflicts_with_reasons".into(),
        conflicts
            .iter()
            .map(|conflict| {
                conflict
                    .get(1)
                    .and_then(|options| options.get(":because"))
                    .cloned()
                    .unwrap_or(Value::Null)
            })
            .collect::<Vec<_>>()
            .into(),
    );
    object.insert(
        "link_overwrite".into(),
        get("link_overwrite_paths")
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    let caveats = get("caveats").and_then(Value::as_str).map(|text| {
        let prefix = paths.prefix.to_string_lossy();
        let cellar = paths.cellar.to_string_lossy();
        crate::api::expand_placeholders(text, paths)
            .replace(prefix.as_ref(), "$HOMEBREW_PREFIX")
            .replace(cellar.as_ref(), "$HOMEBREW_CELLAR")
    });
    object.insert("caveats".into(), caveats.into());
    let rack = origin.rack;
    let installed = rack.map(installed_kegs).unwrap_or_default();
    object.insert("installed".into(), installed.into());
    object.insert(
        "linked_keg".into(),
        rack.and_then(|rack| rack.linked.clone()).into(),
    );
    object.insert(
        "pinned".into(),
        rack.as_ref()
            .is_some_and(|rack| rack.pinned.is_some())
            .into(),
    );
    object.insert("outdated".into(), origin.outdated.into());
    Lifecycle::from_record(record).insert(&mut object);
    object.insert(
        "post_install_steps".into(),
        get("post_install_steps")
            .cloned()
            .unwrap_or_else(|| json!([])),
    );
    object.insert(
        "post_install_defined".into(),
        get("post_install_defined")
            .cloned()
            .unwrap_or(Value::Bool(false)),
    );
    object.insert("service".into(), service(record, paths));
    object.insert("tap_git_head".into(), origin.tap_git_head.clone().into());
    object.insert(
        "ruby_source_path".into(),
        origin.ruby_source_path.clone().into(),
    );
    object.insert(
        "ruby_source_checksum".into(),
        get("ruby_source_checksum").map_or_else(|| json!({}), |sum| json!({ "sha256": sum })),
    );
    // brew: head dependencies appear unless they equal the stable ones; a
    // head-only formula has no stable spec, so they always appear.
    let stable_spec = get("stable_url_args").is_some();
    if head_args.is_some() && (!stable_spec || head_deps != stable_deps) {
        let mut head = Map::new();
        dependency_keys(&head_deps, &mut head);
        object.insert("head_dependencies".into(), Value::Object(head));
    }
    Value::Object(object)
}

/// A minimal object for an installed tap formula that the index does not
/// know (ferment cannot read tap formula files yet): name, tap and the
/// installed kegs.
pub fn installed_tap_formula(rack: &Rack) -> Value {
    json!({
        "name": rack.name,
        "full_name": rack.full_name(),
        "tap": rack.tap(),
        "installed": installed_kegs(rack),
        "linked_keg": rack.linked,
        "pinned": rack.pinned.is_some(),
        "outdated": false,
    })
}

/// The user's preferred languages for cask language variations:
/// `HOMEBREW_CASK_OPTS --language=`, then (macOS) `AppleLanguages`.
fn cask_languages() -> &'static [String] {
    static LANGUAGES: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LANGUAGES.get_or_init(|| {
        let explicit: Vec<String> = std::env::var("HOMEBREW_CASK_OPTS")
            .unwrap_or_default()
            .split_whitespace()
            .filter_map(|opt| opt.strip_prefix("--language="))
            .flat_map(|list| list.split(','))
            .map(str::to_owned)
            .collect();
        if !explicit.is_empty() || !cfg!(target_os = "macos") {
            return explicit;
        }
        std::process::Command::new("/usr/bin/defaults")
            .args(["read", "-g", "AppleLanguages"])
            .stderr(std::process::Stdio::null())
            .output()
            .ok()
            .map(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .split(['\n', ','])
                    .map(|item| {
                        item.trim()
                            .trim_matches(|ch| ch == '"' || ch == '(' || ch == ')')
                            .trim()
                            .to_owned()
                    })
                    .filter(|item| !item.is_empty())
                    .collect()
            })
            .unwrap_or_default()
    })
}

/// `(language, script, region)` of a locale such as `en-CA` or `zh-Hans-CN`.
fn parse_locale(text: &str) -> (Option<String>, Option<String>, Option<String>) {
    let mut language = None;
    let mut script = None;
    let mut region = None;
    for part in text.split(['-', '_']) {
        if language.is_none()
            && (2..=3).contains(&part.len())
            && part.chars().all(|ch| ch.is_ascii_lowercase())
        {
            language = Some(part.to_owned());
        } else if part.len() == 4
            && part
                .chars()
                .next()
                .is_some_and(|ch| ch.is_ascii_uppercase())
        {
            script = Some(part.to_owned());
        } else if (part.len() == 2 && part.chars().all(|ch| ch.is_ascii_uppercase()))
            || (part.len() == 3 && part.chars().all(|ch| ch.is_ascii_digit()))
        {
            region = Some(part.to_owned());
        }
    }
    (language, script, region)
}

/// Merge the language variation brew would pick into a cask record.
fn localize(record: &mut Value) {
    let Some(variations) = record
        .get("language_variations")
        .and_then(Value::as_array)
        .cloned()
    else {
        return;
    };
    let groups: Vec<(Vec<String>, &Value)> = variations
        .iter()
        .map(|variation| {
            let languages = variation
                .get(":languages")
                .and_then(Value::as_array)
                .map(|list| {
                    list.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            (languages, variation)
        })
        .collect();
    let mut chosen = None;
    for wanted in cask_languages() {
        let user = parse_locale(wanted);
        let exact = groups.iter().find(|(languages, _)| {
            languages
                .iter()
                .any(|candidate| parse_locale(candidate) == user)
        });
        let partial = || {
            groups.iter().find(|(languages, _)| {
                languages.iter().any(|candidate| {
                    let (language, script, region) = parse_locale(candidate);
                    language.is_none_or(|value| Some(value) == user.0)
                        && script.is_none_or(|value| Some(value) == user.1)
                        && region.is_none_or(|value| Some(value) == user.2)
                })
            })
        };
        if let Some((_, variation)) = exact.or_else(partial) {
            chosen = Some(*variation);
            break;
        }
    }
    let chosen = chosen.or_else(|| {
        variations
            .iter()
            .find(|variation| variation.get(":default") == Some(&Value::Bool(true)))
    });
    let Some(overrides) = chosen
        .and_then(|variation| variation.get(":overrides"))
        .and_then(Value::as_object)
        .cloned()
    else {
        return;
    };
    if let Some(object) = record.as_object_mut() {
        for (key, value) in overrides {
            object.insert(key, value);
        }
    }
}

/// A cask record with the user's language variation applied, as brew loads it.
pub fn localized_cask(
    index: &Index,
    id: crate::index::CaskId,
) -> anyhow::Result<crate::api::CaskRecord> {
    let mut record: Value = serde_json::from_slice(&index.cask_json(id)?)?;
    localize(&mut record);
    Ok(serde_json::from_value(record)?)
}

/// The install rank brew sorts cask artifacts by.
fn artifact_rank(key: &str) -> u8 {
    match key {
        "preflight_steps" => 0,
        "uninstall_preflight_steps" => 1,
        "preflight" => 2,
        "uninstall" => 3,
        "generated_script" => 4,
        "installer" => 5,
        "pkg" => 6,
        "binary" | "command_wrapper" => 8,
        "manpage" => 9,
        "bash_completion" | "zsh_completion" | "fish_completion" | "pwsh_completion" => 10,
        "generate_completions_from_executable" => 11,
        "postflight_steps" => 12,
        "uninstall_postflight_steps" => 13,
        "postflight" | "uninstall_preflight" | "uninstall_postflight" => 14,
        "zap" => 15,
        _ => 7,
    }
}

/// The directory a moved artifact goes to (`Cask::Config` defaults).
fn artifact_dir(key: &str, appdir: &str, home: &str, prefix: &str) -> Option<String> {
    Some(match key {
        "app" | "suite" | "artifact" => appdir.to_owned(),
        "app_image" => format!("{home}/Applications"),
        "keyboard_layout" => "/Library/Keyboard Layouts".to_owned(),
        "colorpicker" => format!("{home}/Library/ColorPickers"),
        "prefpane" => format!("{home}/Library/PreferencePanes"),
        "qlplugin" => format!("{home}/Library/QuickLook"),
        "mdimporter" => format!("{home}/Library/Spotlight"),
        "dictionary" => format!("{home}/Library/Dictionaries"),
        // brew's Linux defaults (`extend/os/linux/cask/config.rb`).
        "font" if cfg!(target_os = "linux") => format!(
            "{}/fonts",
            std::env::var("HOMEBREW_XDG_DATA_HOME")
                .ok()
                .filter(|dir| !dir.is_empty())
                .unwrap_or_else(|| format!("{home}/.local/share"))
        ),
        "vst_plugin" if cfg!(target_os = "linux") => format!("{home}/.vst"),
        "vst3_plugin" if cfg!(target_os = "linux") => format!("{home}/.vst3"),
        "font" => format!("{home}/Library/Fonts"),
        "service" => format!("{home}/Library/Services"),
        "input_method" => format!("{home}/Library/Input Methods"),
        "internet_plugin" => format!("{home}/Library/Internet Plug-Ins"),
        "audio_unit_plugin" => format!("{home}/Library/Audio/Plug-Ins/Components"),
        "vst_plugin" => format!("{home}/Library/Audio/Plug-Ins/VST"),
        "vst3_plugin" => format!("{home}/Library/Audio/Plug-Ins/VST3"),
        "screen_saver" => format!("{home}/Library/Screen Savers"),
        "binary" | "command_wrapper" => format!("{prefix}/bin"),
        "manpage" => format!("{prefix}/share/man"),
        "bash_completion" => format!("{prefix}/etc/bash_completion.d"),
        "zsh_completion" => format!("{prefix}/share/zsh/site-functions"),
        "fish_completion" => format!("{prefix}/share/fish/vendor_completions.d"),
        "pwsh_completion" => format!("{prefix}/share/pwsh/completions"),
        _ => return None,
    })
}

fn file_stem(name: &str) -> &str {
    match name.rfind('.') {
        Some(dot) if dot > 0 => &name[..dot],
        _ => name,
    }
}

/// The `target` brew reports for a relocated artifact.
fn artifact_target(
    key: &str,
    source: &str,
    target: Option<&str>,
    appdir: &str,
    home: &str,
    prefix: &str,
) -> Option<String> {
    let dir = artifact_dir(key, appdir, home, prefix)?;
    let basename = source
        .trim_end_matches('/')
        .rsplit('/')
        .next()
        .unwrap_or(source);
    let name = target.unwrap_or(basename);
    let name = match key {
        "bash_completion" => file_stem(name).to_owned(),
        "zsh_completion" if name.starts_with('_') => name.to_owned(),
        "zsh_completion" => format!("_{}", file_stem(name)),
        "fish_completion" if name.ends_with(".fish") => name.to_owned(),
        "fish_completion" => format!("{}.fish", file_stem(name)),
        "pwsh_completion" if name.starts_with('_') && name.ends_with(".ps1") => name.to_owned(),
        "pwsh_completion" => format!("_{}.ps1", file_stem(name)),
        "manpage" => {
            let section = regex::Regex::new(r"\.([1-8]|n|l)(?:\.gz)?$")
                .expect("valid regex")
                .captures(source)
                .and_then(|found| found.get(1))
                .map_or("1", |m| m.as_str())
                .to_owned();
            return Some(format!("{dir}/man{section}/{name}"));
        }
        _ => name.to_owned(),
    };
    if name.starts_with('/') {
        return Some(name);
    }
    if name == "~" || name.starts_with("~/") {
        return Some(format!("{home}{}", &name[1..]));
    }
    Some(format!("{dir}/{name}"))
}

/// Replace placeholders (`$APPDIR`, `$HOMEBREW_PREFIX`, ...) in every string.
fn expand_cask(value: &Value, paths: &Paths, appdir: &str) -> Value {
    match value {
        Value::String(text) => Value::String(crate::api::expand_placeholders(
            &text.replace("$APPDIR", appdir),
            paths,
        )),
        Value::Array(items) => Value::Array(
            items
                .iter()
                .map(|item| expand_cask(item, paths, appdir))
                .collect(),
        ),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, value)| (key.clone(), expand_cask(value, paths, appdir)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// brew's `artifacts_list` for a cask record.
fn cask_artifacts(record: &Value, paths: &Paths, appdir: &str) -> Vec<Value> {
    let home = std::env::var("HOME").unwrap_or_default();
    let prefix = paths.prefix.to_string_lossy().into_owned();
    let mut entries: Vec<(u8, Value)> = Vec::new();
    for raw in record
        .get("raw_artifacts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let Some(items) = raw.as_array() else {
            continue;
        };
        let Some(key) = items.first().and_then(Value::as_str) else {
            continue;
        };
        let key = unsymbol(key);
        let mut args: Vec<Value> = Vec::new();
        let mut block = false;
        for item in &items[1..] {
            match item {
                Value::String(text) if text == ":empty_block" => block = true,
                Value::Array(list) => args.extend(
                    list.iter()
                        .map(|value| expand_cask(&decode(value), paths, appdir)),
                ),
                other => args.push(expand_cask(&decode(other), paths, appdir)),
            }
        }
        let rank = artifact_rank(key);
        if block
            && args.is_empty()
            && matches!(
                key,
                "preflight" | "postflight" | "uninstall_preflight" | "uninstall_postflight"
            )
        {
            entries.push((rank, json!({ key: null })));
            continue;
        }
        // Completions generated from an executable always list these options.
        if key == "generate_completions_from_executable" {
            match args.iter_mut().find(|value| value.is_object()) {
                Some(Value::Object(options)) => {
                    let mut filled = Map::new();
                    for option in ["base_name", "shell_parameter_format", "shells"] {
                        filled.insert(
                            option.into(),
                            options.get(option).cloned().unwrap_or(Value::Null),
                        );
                    }
                    for (option, value) in options.iter() {
                        filled
                            .entry(option.clone())
                            .or_insert_with(|| value.clone());
                    }
                    *options = filled;
                }
                _ => args.push(
                    json!({ "base_name": null, "shell_parameter_format": null, "shells": null }),
                ),
            }
            entries.push((rank, json!({ key: args })));
            continue;
        }
        // `to_args` drops blank values.
        args.retain(|value| {
            !matches!(value, Value::Null)
                && value != &json!({})
                && value != &json!([])
                && value != &json!("")
        });
        let mut entry = Map::new();
        let source = args
            .first()
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        let target = args
            .iter()
            .find_map(|value| value.get("target"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        entry.insert(key.to_owned(), Value::Array(args));
        if let Some(target) =
            artifact_target(key, &source, target.as_deref(), appdir, &home, &prefix)
        {
            entry.insert("target".into(), target.into());
        }
        entries.push((rank, Value::Object(entry)));
    }
    entries.sort_by_key(|(rank, _)| *rank);
    entries.into_iter().map(|(_, entry)| entry).collect()
}

/// brew's `depends_on` hash: `macos` as `{">=": ["14"]}` style requirements.
fn cask_depends_on(record: &Value) -> Value {
    let Some(args) = record.get("depends_on_args").and_then(Value::as_object) else {
        return json!({});
    };
    let mut out = Map::new();
    for (key, value) in args {
        let key = unsymbol(key);
        let converted = match key {
            "macos" | "maximum_macos" => {
                let number = |symbol: &str| {
                    macos_version_number(unsymbol(symbol))
                        .unwrap_or_else(|| unsymbol(symbol).to_owned())
                };
                match value {
                    Value::String(symbol) if symbol == ":any" => json!({}),
                    Value::String(symbol) if key == "macos" => json!({ ">=": [number(symbol)] }),
                    Value::String(symbol) => json!({ "<=": [number(symbol)] }),
                    Value::Array(list) => {
                        json!({ "==": list.iter().filter_map(Value::as_str).map(number).collect::<Vec<_>>() })
                    }
                    other => decode(other),
                }
            }
            "arch" => {
                let arches: Vec<Value> = match value {
                    Value::Array(list) => list
                        .iter()
                        .filter_map(Value::as_str)
                        .map(|arch| unsymbol(arch).to_owned())
                        .collect(),
                    Value::String(arch) => vec![unsymbol(arch).to_owned()],
                    _ => Vec::new(),
                }
                .into_iter()
                .map(|arch| match arch.as_str() {
                    "arm64" => json!({ "type": "arm", "bits": 64 }),
                    "intel" | "x86_64" => json!({ "type": "intel", "bits": 64 }),
                    other => json!({ "type": other, "bits": 64 }),
                })
                .collect();
                Value::Array(arches)
            }
            _ => decode(value),
        };
        out.insert(key.to_owned(), converted);
    }
    Value::Object(out)
}

/// brew's `Cask#to_h` for a homebrew/cask cask.
pub fn cask(config: &Config, index: &Index, id: crate::index::CaskId) -> anyhow::Result<Value> {
    let token = index.cask_token(id);
    let record: Value = serde_json::from_slice(&index.cask_json(id)?)?;
    // Old tokens: cask renames, and formulae that migrated to this cask.
    let migrated = format!("homebrew/cask/{token}");
    let mut old_tokens: Vec<String> = index
        .cask_rename_pairs()
        .filter(|(_, new)| *new == token)
        .map(|(old, _)| old.to_owned())
        .collect();
    old_tokens.extend(
        index
            .formula_migration_pairs()
            .filter(|(_, tap)| *tap == migrated)
            .map(|(old, _)| old.to_owned()),
    );
    let outdated = |cask: &InstalledCask| {
        crate::outdated::cask(index, cask, id, crate::outdated::Greedy::default()).is_some()
    };
    Ok(cask_object(
        config,
        record,
        &CaskOrigin {
            token,
            full_token: token,
            tap: "homebrew/cask",
            old_tokens,
            tap_git_head: Some(index.meta.cask_tap_git_head.clone()),
            outdated: &outdated,
        },
    ))
}

/// The `info --json=v2` object of a third-party tap cask from the record
/// that `ferment-rb` evaluated (`tap::load_cask_json`).
pub fn tap_cask(config: &Config, tap: &crate::tap::TapName, token: &str, record: Value) -> Value {
    let version = record
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let outdated = |cask: &InstalledCask| cask.version != version;
    cask_object(
        config,
        record,
        &CaskOrigin {
            token,
            full_token: &format!("{}/{token}", tap.full()),
            tap: &tap.full(),
            old_tokens: Vec::new(),
            tap_git_head: crate::tap::git_head(&tap.path(&config.paths)),
            outdated: &outdated,
        },
    )
}

/// What a cask's `info --json=v2` object needs beyond its record.
struct CaskOrigin<'a> {
    token: &'a str,
    full_token: &'a str,
    tap: &'a str,
    old_tokens: Vec<String>,
    tap_git_head: Option<String>,
    outdated: &'a dyn Fn(&InstalledCask) -> bool,
}

fn cask_object(config: &Config, mut record: Value, origin: &CaskOrigin<'_>) -> Value {
    let paths = &config.paths;
    let token = origin.token;
    localize(&mut record);
    let appdir = crate::cask::appdir();
    let get = |key: &str| record.get(key);
    let mut object = Map::new();
    object.insert("token".into(), token.into());
    object.insert("full_token".into(), origin.full_token.into());
    object.insert("old_tokens".into(), origin.old_tokens.clone().into());
    object.insert("tap".into(), origin.tap.into());
    object.insert(
        "name".into(),
        get("names").cloned().unwrap_or_else(|| json!([])),
    );
    object.insert("desc".into(), get("desc").cloned().unwrap_or(Value::Null));
    object.insert(
        "homepage".into(),
        get("homepage").cloned().unwrap_or(Value::Null),
    );
    object.insert(
        "url".into(),
        get("url_args")
            .and_then(|args| args.get(0))
            .cloned()
            .unwrap_or(Value::Null),
    );
    // Keys lose their colon; symbol values such as `:fake` are kept as written.
    fn decode_keys(value: &Value) -> Value {
        match value {
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(key, value)| match (unsymbol(key), value) {
                        ("using", Value::String(using)) => (
                            "using".to_owned(),
                            Value::String(unsymbol(using).to_owned()),
                        ),
                        (key, value) => (key.to_owned(), decode_keys(value)),
                    })
                    .collect(),
            ),
            Value::Array(items) => Value::Array(items.iter().map(decode_keys).collect()),
            other => other.clone(),
        }
    }
    let url_specs = get("url_kwargs")
        .filter(|specs| specs.is_object())
        .map_or_else(|| json!({}), decode_keys);
    object.insert("url_specs".into(), url_specs);
    object.insert(
        "version".into(),
        get("version")
            .and_then(Value::as_str)
            .unwrap_or("latest")
            .into(),
    );
    let no_autobump = get("no_autobump_message").and_then(Value::as_str);
    object.insert("autobump".into(), no_autobump.is_none().into());
    object.insert(
        "no_autobump_message".into(),
        no_autobump.map(|text| unsymbol(text).to_owned()).into(),
    );
    object.insert(
        "skip_livecheck".into(),
        get("skip_livecheck").cloned().unwrap_or(Value::Bool(false)),
    );
    let installed = InstalledCask::read(paths, token);
    object.insert(
        "installed".into(),
        installed.as_ref().map(|cask| cask.version.clone()).into(),
    );
    object.insert(
        "installed_time".into(),
        installed
            .as_ref()
            .and_then(InstalledCask::install_time)
            .into(),
    );
    let artifacts = cask_artifacts(&record, paths, &appdir);
    let app_target = artifacts
        .iter()
        .find(|entry| entry.get("app").is_some())
        .and_then(|entry| entry.get("target"))
        .and_then(Value::as_str);
    let (bundle_version, bundle_short_version) = app_target
        .and_then(|app| bundle_versions(std::path::Path::new(app)))
        .unwrap_or((None, None));
    object.insert("bundle_version".into(), bundle_version.into());
    object.insert("bundle_short_version".into(), bundle_short_version.into());
    object.insert(
        "pinned".into(),
        installed
            .as_ref()
            .is_some_and(|cask| cask.pinned.is_some())
            .into(),
    );
    object.insert(
        "pinned_version".into(),
        installed
            .as_ref()
            .and_then(|cask| cask.pinned.clone())
            .into(),
    );
    let outdated = installed
        .as_ref()
        .is_some_and(|cask| (origin.outdated)(cask));
    object.insert("outdated".into(), outdated.into());
    let sha256 = get("sha256")
        .and_then(Value::as_str)
        .map(|sha| unsymbol(sha).to_owned());
    object.insert("sha256".into(), sha256.into());
    object.insert("artifacts".into(), artifacts.into());
    let caveats = get("raw_caveats")
        .and_then(Value::as_str)
        .map(|text| crate::api::expand_placeholders(&text.replace("$APPDIR", &appdir), paths));
    object.insert("caveats".into(), caveats.into());
    object.insert(
        "caveats_rosetta".into(),
        get("caveats_rosetta")
            .filter(|value| value.as_bool() == Some(true))
            .cloned()
            .into(),
    );
    object.insert("depends_on".into(), cask_depends_on(&record));
    object.insert(
        "conflicts_with".into(),
        get("conflicts_with_args")
            .map(decode)
            .unwrap_or(Value::Null),
    );
    object.insert(
        "container".into(),
        get("container_args").map(decode).unwrap_or(Value::Null),
    );
    let rename: Vec<Value> = get("renames")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|pair| json!({ "from": pair.get(0), "to": pair.get(1) }))
        .collect();
    object.insert("rename".into(), rename.into());
    object.insert(
        "auto_updates".into(),
        get("auto_updates")
            .filter(|value| value.as_bool() == Some(true))
            .cloned()
            .into(),
    );
    Lifecycle::from_record(&record).insert(&mut object);
    object.insert("tap_git_head".into(), origin.tap_git_head.clone().into());
    object.insert(
        "languages".into(),
        get("languages").cloned().unwrap_or_else(|| json!([])),
    );
    object.insert(
        "ruby_source_path".into(),
        get("ruby_source_path").cloned().unwrap_or(Value::Null),
    );
    object.insert(
        "ruby_source_checksum".into(),
        get("ruby_source_checksum")
            .map(decode)
            .unwrap_or_else(|| json!({})),
    );
    Value::Object(object)
}

/// `CFBundleVersion` and `CFBundleShortVersionString` of an app bundle,
/// read with `plutil` because most `Info.plist` files are binary.
fn bundle_versions(app: &std::path::Path) -> Option<(Option<String>, Option<String>)> {
    let plist = app.join("Contents/Info.plist");
    if !plist.is_file() {
        return None;
    }
    let output = std::process::Command::new("/usr/bin/plutil")
        .args(["-convert", "json", "-o", "-"])
        .arg(&plist)
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let info: Value = serde_json::from_slice(&output.stdout).ok()?;
    let field = |key: &str| info.get(key).and_then(Value::as_str).map(str::to_owned);
    Some((
        field("CFBundleVersion"),
        field("CFBundleShortVersionString"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn licenses_render_like_spdx() {
        let all =
            json!({":all_of": ["BSD-3-Clause", {"GPL-2.0-or-later": {":with": "x-exception"}}]});
        assert_eq!(
            license_string(&all, false),
            "BSD-3-Clause AND (GPL-2.0-or-later WITH x-exception)"
        );
        let with = json!({"GPL-3.0-or-later": {":with": "GCC-exception-3.1"}});
        assert_eq!(
            license_string(&with, false),
            "GPL-3.0-or-later WITH GCC-exception-3.1"
        );
        assert_eq!(
            license_string(&json!(":public_domain"), false),
            "LicenseRef-Homebrew-public-domain"
        );
    }

    #[test]
    fn symbols_lose_their_colon() {
        assert_eq!(
            decode(&json!({":because": ":unmaintained"})),
            json!({"because": "unmaintained"})
        );
        assert_eq!(unsymbol("\\:literal"), ":literal");
    }
}
