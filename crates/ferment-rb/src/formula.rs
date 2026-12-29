//! `class Name < Formula` files: stanza recording, the API record, path
//! helpers and the install-time functions.

use std::path::PathBuf;
use std::rc::Rc;

use serde_json::{Map, Value as Json, json};

use crate::ast::Node;
use crate::interp::{
    Args, BlockArg, Collector, Dsl, Flow, Interp, Method, R, Receiver, invalid, unsupported,
};
use crate::parser::parse;
use crate::value::{
    Closure, MACOS_RELEASES, Scope, Shared, Value, compact_blank, compare_macos, escape_api_string,
    version_from_url,
};
use crate::{Error, ErrorKind, Host, InstallContext, Os};

#[derive(Default)]
pub(crate) struct FormulaState<'a> {
    /// `version` inside `head do`.
    head_version: Option<String>,
    pub class_name: Option<String>,
    desc: Option<String>,
    homepage: Option<String>,
    version: Option<String>,
    url: Option<(String, Json)>,
    sha256: Option<String>,
    head: Option<Json>,
    license: Option<Json>,
    revision: i64,
    version_scheme: i64,
    compatibility_version: Option<i64>,
    /// Dependencies and requirements (`":macos"`, `{":xcode": [...]}`) in
    /// declaration order, with the spec they belong to.
    deps: Vec<(Spec, Json)>,
    uses_from_macos: Vec<(Spec, Json)>,
    conflicts: Vec<Json>,
    keg_only: Option<Json>,
    deprecate: Option<Json>,
    disable: Option<Json>,
    link_overwrite: Vec<Json>,
    pour_bottle: Option<Json>,
    bottle: Option<BottleState>,
    service: Option<Rc<Closure<'a>>>,
    incompatible: Vec<String>,
    patches: usize,
    /// `stable_patches` entries in the internal API shape.
    patch_list: Vec<Json>,
    resources: Vec<crate::ResourceSpec>,
    post_install_steps: Vec<Json>,
    /// `{"option", "description"}` in declaration order, including the ones
    /// `:optional` and `:recommended` dependencies add.
    options: Vec<Json>,
    /// The spec of the block being evaluated (`stable do`, `head do`).
    spec: Spec,
    skip_livecheck: bool,
    no_autobump: Option<Json>,
    skip_clean: Vec<Json>,
    in_head: bool,
}

impl FormulaState<'_> {
    /// The `--with-x`/`--without-x` flags declared so far.
    pub(crate) fn option_flags(&self) -> Vec<String> {
        self.options
            .iter()
            .filter_map(|option| {
                option
                    .get("option")
                    .and_then(Json::as_str)
                    .map(str::to_owned)
            })
            .collect()
    }
}

/// Which spec a dependency belongs to: both (top level), or only the one
/// whose block declared it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Spec {
    #[default]
    Both,
    Stable,
    Head,
}

#[derive(Default)]
pub(crate) struct BottleState {
    root_url: Option<String>,
    manifest_sha256: Option<String>,
    rebuild: i64,
    cellar: Option<Json>,
    /// `(tag, sha256, cellar)` per `sha256` line.
    specs: Vec<(String, String, Option<Json>)>,
}

#[derive(Default)]
pub(crate) struct ServiceState {
    run: Option<Json>,
    run_kwargs: Option<Json>,
    name: Option<Json>,
    fields: Vec<(&'static str, Json)>,
}

/// Service keys in the order `Homebrew::Service.from_hash` emits them.
const SERVICE_KEYS: &[&str] = &[
    "environment_variables",
    "run_type",
    "process_type",
    "working_dir",
    "root_dir",
    "input_path",
    "log_path",
    "error_log_path",
    "interval",
    "cron",
    "launch_only_once",
    "require_root",
    "restart_delay",
    "throttle_interval",
    "stop_timeout",
    "nice",
    "macos_legacy_timers",
    "sockets",
    "keep_alive",
];

const DEP_TAG_ORDER: &[&str] = &["build", "test", "recommended", "optional", "no_linkage"];

/// A loaded formula. It keeps the parsed file so that `run_install` and
/// `caveats` can evaluate `def install` and `def caveats` later.
pub struct FormulaDef {
    /// The formula file first, then the tap files it requires.
    files: Vec<(PathBuf, Vec<Node>)>,
    /// `Formulary.class_s(name)` when the formula file defines that class.
    formula_class: Option<String>,
    name: String,
    host: Host,
    record: Json,
    url: Option<String>,
    sha256: Option<String>,
    version: Option<String>,
    has_install: bool,
    has_post_install: bool,
    has_fetch: bool,
    resources: Vec<crate::ResourceSpec>,
}

impl std::fmt::Debug for FormulaDef {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FormulaDef")
            .field("name", &self.name)
            .field("record", &self.record)
            .finish_non_exhaustive()
    }
}

/// Evaluate a formula file for `host`. `name` is the formula name (the file
/// name without `.rb`), used by `pkgshare`, `doc`, `opt_prefix` and friends.
pub fn load_formula(source: &str, name: &str, host: &Host) -> Result<FormulaDef, Error> {
    load(source, None, name, host)
}

/// [`load_formula`] for the file at `file` in the tap at `tap_root`: the
/// formula can `require` and `require_relative` the tap's own Ruby files,
/// and `__dir__`/`__FILE__` work.
pub fn load_formula_file(
    source: &str,
    file: &std::path::Path,
    tap_root: &std::path::Path,
    name: &str,
    host: &Host,
) -> Result<FormulaDef, Error> {
    load(source, Some((file, tap_root)), name, host)
}

/// brew's `Formulary.class_s`: the class name a formula file must define.
pub(crate) fn class_s(name: &str) -> String {
    let mut chars = name.chars();
    let capitalized: String = match chars.next() {
        Some(first) => first
            .to_uppercase()
            .chain(chars.flat_map(char::to_lowercase))
            .collect(),
        None => String::new(),
    };
    let mut out = String::new();
    let mut upper_next = false;
    for c in capitalized.chars() {
        if matches!(c, '-' | '_' | '.' | ' ' | '\t' | '\n') && !upper_next {
            upper_next = true;
            continue;
        }
        if upper_next {
            if c.is_ascii_alphanumeric() {
                out.extend(c.to_uppercase());
                upper_next = false;
                continue;
            }
            out.push('-');
            upper_next = false;
        }
        out.push(c);
    }
    let out = out.replace('+', "x");
    // `(.)@(\d)` -> `\1AT\2`, first occurrence.
    match out.char_indices().find(|(i, c)| {
        *c == '@' && *i > 0 && out[i + 1..].starts_with(|d: char| d.is_ascii_digit())
    }) {
        Some((i, _)) => format!("{}AT{}", &out[..i], &out[i + 1..]),
        None => out,
    }
}

/// Paths the Ruby file `source` (at `file`) requires by a literal path
/// relative to its own directory.
fn required_paths(source: &str, file: &std::path::Path) -> Vec<PathBuf> {
    // `File.expand_path("../x", __FILE__)` is relative to the file itself,
    // the others to its directory. Each pattern comes with a text that every
    // match contains, so that most files need no regular expression.
    const FROM_FILE: &str =
        r#"require\s*\(?\s*File\.expand_path\(\s*["']([^"'#\n]+)["']\s*,\s*__FILE__\s*\)"#;
    const PATTERNS: &[(&str, &str)] = &[
        ("File.expand_path(", FROM_FILE),
        (
            "require_relative",
            r#"require_relative\s*\(?\s*["']([^"'#\n]+)["']"#,
        ),
        (
            "File.expand_path(",
            r#"require\s*\(?\s*File\.expand_path\(\s*["']([^"'#\n]+)["']\s*,\s*(?:__dir__|File\.dirname\(\s*__FILE__\s*\))\s*\)"#,
        ),
        (
            "File.join(",
            r#"require\s*\(?\s*File\.join\(\s*(?:__dir__|File\.dirname\(\s*__FILE__\s*\))\s*,\s*["']([^"'#\n]+)["']"#,
        ),
        (
            "#{__dir__}/",
            r#"require\s*\(?\s*["']#\{__dir__\}/([^"'\n]+)["']"#,
        ),
    ];
    let mut out = Vec::new();
    for (text, pattern) in PATTERNS {
        if !source.contains(text) {
            continue;
        }
        let base = if *pattern == FROM_FILE {
            file
        } else {
            file.parent().unwrap_or(file)
        };
        let re = regex::Regex::new(pattern).expect("require pattern");
        for caps in re.captures_iter(source) {
            let mut path = crate::interp::normalize(&base.join(&caps[1]));
            if path.extension().is_none() {
                path.set_extension("rb");
            }
            out.push(path);
        }
    }
    out
}

fn load(
    source: &str,
    file: Option<(&std::path::Path, &std::path::Path)>,
    name: &str,
    host: &Host,
) -> Result<FormulaDef, Error> {
    let program = parse(source)?;
    let expected = class_s(name);
    let formula_class = program
        .iter()
        .any(|node| matches!(&node.kind, crate::ast::Kind::Class { name, .. } if *name == expected))
        .then_some(expected);
    let mut files: Vec<(PathBuf, Vec<Node>)> = vec![(
        file.map(|(f, _)| crate::interp::normalize(f))
            .unwrap_or_default(),
        program,
    )];
    if let Some((main, tap_root)) = file {
        // The tap's own files only, at most 64 of them.
        let root = std::fs::canonicalize(tap_root).unwrap_or_else(|_| tap_root.to_path_buf());
        let mut queue = required_paths(source, main);
        while let Some(path) = queue.pop() {
            if files.len() >= 64 || files.iter().any(|(p, _)| *p == path) {
                continue;
            }
            let inside = std::fs::canonicalize(&path).is_ok_and(|real| real.starts_with(&root));
            let Ok(text) = std::fs::read_to_string(&path)
                .map_err(|_| ())
                .and_then(|t| inside.then_some(t).ok_or(()))
            else {
                continue;
            };
            let parsed = parse(&text).map_err(|mut e| {
                e.message = format!("{}: {}", path.display(), e.message);
                e
            })?;
            queue.extend(required_paths(&text, &path));
            files.push((path, parsed));
        }
    }
    let mut it = Interp::new(host, name, Dsl::Formula(Box::default()), None);
    it.files = files
        .iter()
        .map(|(p, body)| (p.clone(), body.as_slice()))
        .collect();
    it.file = files[0].0.clone();
    it.formula_class = formula_class.clone();
    let scope = Scope::root();
    it.eval_body(&files[0].1, &scope)
        .map_err(|f| f.into_error(0))?;
    let Dsl::Formula(st) = &mut it.dsl else {
        unreachable!("formula DSL")
    };
    if st.class_name.is_none() {
        return Err(Error::new(
            ErrorKind::Invalid,
            0,
            "the file defines no `class Name < Formula`; a formula file must define exactly one",
        ));
    }
    let service = st.service.take();
    let service_json = match service {
        Some(c) => {
            it.collector = Collector::Service(ServiceState::default());
            let r = it.yield_block(&BlockArg::Closure(c.clone()), Vec::new(), c.line);
            let Collector::Service(s) = std::mem::replace(&mut it.collector, Collector::None)
            else {
                unreachable!("service collector")
            };
            r.map_err(|f| f.into_error(c.line))?;
            Some(s)
        }
        None => None,
    };
    // Static caveats: evaluated with placeholder paths, omitted if they need install-time state.
    let caveats = match it.methods.get("caveats").cloned() {
        // brew keeps an empty String ("") and shows nil as null.
        Some(m) => match it.call_user("caveats", m, Args::default(), 0) {
            Ok(Value::Nil) | Err(_) => None,
            Ok(value) => Some(value.to_s()),
        },
        None => None,
    };
    let has_install = it.methods.contains_key("install");
    let has_post_install = it.methods.contains_key("post_install");
    let has_fetch = it.methods.contains_key("fetch");
    let version = it.current_version();
    let Dsl::Formula(st) = &mut it.dsl else {
        unreachable!("formula DSL")
    };
    let mut record = build_record(st, host, name, &version, caveats, service_json);
    if has_post_install && let Json::Object(m) = &mut record {
        m.insert("post_install_defined".into(), json!(true));
    }
    Ok(FormulaDef {
        name: name.to_string(),
        host: host.clone(),
        url: st.url.as_ref().map(|(u, _)| u.clone()),
        sha256: st.sha256.clone(),
        version: (!version.is_empty()).then_some(version),
        has_install,
        has_post_install,
        has_fetch,
        resources: st.resources.clone(),
        record,
        files,
        formula_class,
    })
}

fn build_record(
    st: &FormulaState<'_>,
    host: &Host,
    name: &str,
    version: &str,
    caveats: Option<String>,
    service: Option<ServiceState>,
) -> Json {
    let mut rec = Map::new();
    // An explicit empty `desc ""` stays "" like brew's.
    for (key, value) in [("desc", &st.desc), ("homepage", &st.homepage)] {
        if let Some(value) = value {
            rec.insert(key.into(), json!(value));
        }
    }
    // Options keep an empty description, as brew's `info` does.
    if !st.options.is_empty() {
        rec.insert("options".into(), Json::Array(st.options.clone()));
    }
    let mut put = |k: &str, v: Json| {
        if let Some(v) = compact_blank(v, false) {
            rec.insert(k.to_string(), v);
        }
    };
    put("license", st.license.clone().unwrap_or(Json::Null));
    put("stable_version", json!(version));
    put("revision", json!(st.revision));
    put("version_scheme", json!(st.version_scheme));
    put("compatibility_version", json!(st.compatibility_version));
    if let Some((url, specs)) = &st.url {
        let mut args = vec![json!(url)];
        if let Some(specs) = compact_blank(specs.clone(), false) {
            args.push(specs);
        }
        put("stable_url_args", Json::Array(args));
    }
    put("stable_checksum", json!(st.sha256));
    put("head_url_args", st.head.clone().unwrap_or(Json::Null));
    let for_spec = |list: &[(Spec, Json)], spec: Spec| -> Json {
        Json::Array(
            list.iter()
                .filter(|(of, _)| *of == Spec::Both || *of == spec)
                .map(|(_, entry)| entry.clone())
                .collect(),
        )
    };
    put("stable_dependencies", for_spec(&st.deps, Spec::Stable));
    put(
        "stable_uses_from_macos",
        for_spec(&st.uses_from_macos, Spec::Stable),
    );
    if st.head.is_some() {
        put("head_dependencies", for_spec(&st.deps, Spec::Head));
        put(
            "head_uses_from_macos",
            for_spec(&st.uses_from_macos, Spec::Head),
        );
    }
    put("stable_patches", Json::Array(st.patch_list.clone()));

    put("skip_livecheck", json!(st.skip_livecheck));
    put(
        "no_autobump_args",
        st.no_autobump.clone().unwrap_or(Json::Null),
    );
    put("conflicts", Json::Array(st.conflicts.clone()));
    put("keg_only_args", st.keg_only.clone().unwrap_or(Json::Null));
    put("deprecate_args", st.deprecate.clone().unwrap_or(Json::Null));
    put(
        "link_overwrite_paths",
        Json::Array(st.link_overwrite.clone()),
    );
    put(
        "pour_bottle_args",
        st.pour_bottle.clone().unwrap_or(Json::Null),
    );
    let empty_caveats = caveats.as_deref() == Some("");
    put("caveats", json!(caveats));
    put("head_version", json!(st.head_version));
    if let Some(s) = service {
        let run = s.run.map(|r| json!([r])).unwrap_or(Json::Null);
        put("service_run_args", run);
        put("service_run_kwargs", s.run_kwargs.unwrap_or(Json::Null));
        put("service_name_args", s.name.unwrap_or(Json::Null));
        let mut args = Vec::new();
        for key in SERVICE_KEYS {
            let value = match (*key, s.fields.iter().find(|(k, _)| k == key)) {
                (_, Some((_, v))) => v.clone(),
                ("run_type", None) => json!(":immediate"),
                _ => continue,
            };
            args.push(json!([format!(":{key}"), value]));
        }
        // `service_args` keeps false and 0 values.
        if let Some(v) = compact_blank(Json::Array(args), true) {
            rec.insert("service_args".into(), v);
        }
    }
    if let Some(b) = &st.bottle {
        bottle_fields(b, host, &mut rec);
        let pkg_version = if st.revision > 0 {
            format!("{version}_{}", st.revision)
        } else {
            version.to_owned()
        };
        rec.insert("bottle_spec".into(), bottle_spec(b, name, &pkg_version));
    }
    if !st.post_install_steps.is_empty() {
        rec.insert(
            "post_install_steps".into(),
            Json::Array(st.post_install_steps.clone()),
        );
    }
    if let Some(d) = &st.disable {
        rec.insert("disable_args".into(), d.clone());
    }
    if !st.incompatible.is_empty() {
        rec.insert("incompatible".into(), json!(true));
    }
    // An empty caveats String stays in the record, as in brew's API.
    if empty_caveats {
        rec.insert("caveats".into(), json!(""));
    }
    Json::Object(rec)
}

/// The bottle tag for `host` (`arm64_sonoma`, `sonoma`, `x86_64_linux`).
fn host_bottle_tag(host: &Host) -> Option<String> {
    match host.os {
        Os::Linux => Some(
            if host.arch == crate::Arch::Arm64 {
                "arm64_linux"
            } else {
                "x86_64_linux"
            }
            .to_string(),
        ),
        Os::Macos => {
            let v = host.macos_version?;
            let name = MACOS_RELEASES
                .iter()
                .find(|(_, a, b)| compare_macos(v, (*a, *b)).is_eq())?
                .0;
            Some(if host.arch == crate::Arch::Arm64 {
                format!("arm64_{name}")
            } else {
                name.to_string()
            })
        }
    }
}

/// The cellar brew assumes for a bottle tag without `cellar:`
/// (`Utils::Bottles::Tag#default_cellar`).
fn default_cellar(tag: &str) -> &'static str {
    if tag.ends_with("_linux") {
        "/home/linuxbrew/.linuxbrew/Cellar"
    } else if tag.starts_with("arm64_") {
        "/opt/homebrew/Cellar"
    } else {
        "/usr/local/Cellar"
    }
}

/// The download URL of a bottle by brew's rules (`Utils::Bottles.path_resolved_basename`):
/// a GitHub Packages root URL (`https://ghcr.io/v2/<org>/<repo>`) serves
/// `<image>/blobs/sha256:<sha>` (`@` becomes `/`, `+` becomes `x`); any other
/// root serves the URL-encoded `<name>-<version>.<tag>.bottle[.<rebuild>].tar.gz`.
pub fn bottle_url(
    root: &str,
    name: &str,
    pkg_version: &str,
    tag: &str,
    rebuild: u64,
    sha256: &str,
) -> String {
    let rest = root
        .strip_prefix("https://ghcr.io/v2/")
        .or_else(|| root.strip_prefix("docker://ghcr.io/"));
    if let Some(rest) = rest {
        let mut parts = rest.split('/');
        let valid = |part: &&str| {
            !part.is_empty()
                && part
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        };
        if let (Some(org), Some(repo)) = (parts.next().filter(valid), parts.next().filter(valid)) {
            return format!(
                "https://ghcr.io/v2/{}/{}/{}/blobs/sha256:{sha256}",
                org.to_ascii_lowercase(),
                repo.trim_start_matches("homebrew-"),
                name.replace('@', "/").replace('+', "x")
            );
        }
    }
    let rebuild = if rebuild > 0 {
        format!(".{rebuild}")
    } else {
        String::new()
    };
    let file = format!("{name}-{pkg_version}.{tag}.bottle{rebuild}.tar.gz");
    let encoded: String = file
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    format!("{root}/{encoded}")
}

/// brew's `Formula#bottle_hash` for every tag of the `bottle do` block.
fn bottle_spec(b: &BottleState, name: &str, pkg_version: &str) -> Json {
    let root = b
        .root_url
        .clone()
        .unwrap_or_else(|| "https://ghcr.io/v2/homebrew/core".to_owned());
    let rebuild = u64::try_from(b.rebuild).unwrap_or(0);
    let mut files = Map::new();
    for (tag, sha, cellar) in &b.specs {
        let tag = &canonical_tag(tag);
        let cellar = cellar
            .clone()
            .or_else(|| b.cellar.clone())
            .unwrap_or_else(|| json!(default_cellar(tag)));
        files.insert(
            tag.clone(),
            json!({
                "cellar": cellar,
                "url": bottle_url(&root, name, pkg_version, tag, rebuild, sha),
                "sha256": sha,
            }),
        );
    }
    let mut spec = Map::new();
    spec.insert("rebuild".into(), json!(rebuild));
    spec.insert("root_url".into(), json!(root));
    if let Some(manifest) = &b.manifest_sha256 {
        spec.insert("manifest_sha256".into(), json!(manifest));
    }
    spec.insert("files".into(), Json::Object(files));
    Json::Object(spec)
}

/// brew's `Utils::Bottles::Tag#to_sym`: an Intel macOS tag is the bare
/// release name only while brew still supports that release (`MacOSVersion::SYMBOLS`);
/// older ones (`sierra`) print as `x86_64_sierra`.
fn canonical_tag(tag: &str) -> String {
    const SUPPORTED: &[&str] = &[
        "golden_gate",
        "tahoe",
        "sequoia",
        "sonoma",
        "ventura",
        "monterey",
        "big_sur",
    ];
    if tag == "all" {
        return tag.to_owned();
    }
    let (arch, system) = if let Some(rest) = ["x86_64_", "intel_"]
        .iter()
        .find_map(|prefix| tag.strip_prefix(prefix))
    {
        ("x86_64", rest)
    } else if let Some(rest) = ["arm64_", "arm_", "aarch64_"]
        .iter()
        .find_map(|prefix| tag.strip_prefix(prefix))
    {
        ("arm64", rest)
    } else {
        ("x86_64", tag)
    };
    let macos = SUPPORTED.contains(&system);
    if macos && arch == "x86_64" {
        system.to_owned()
    } else {
        format!("{arch}_{system}")
    }
}

fn bottle_fields(b: &BottleState, host: &Host, rec: &mut Map<String, Json>) {
    let exact = host_bottle_tag(host);
    let pick = b
        .specs
        .iter()
        .find(|(t, _, _)| Some(t) == exact.as_ref())
        .or_else(|| b.specs.iter().find(|(t, _, _)| t == "all"))
        .or_else(|| {
            // Older macOS bottles of the same architecture run on newer macOS.
            let current = host.macos_version?;
            if host.os != Os::Macos {
                return None;
            }
            b.specs
                .iter()
                .filter_map(|spec| {
                    let release = if host.arch == crate::Arch::Arm64 {
                        spec.0.strip_prefix("arm64_")?
                    } else {
                        spec.0.as_str()
                    };
                    let v = MACOS_RELEASES
                        .iter()
                        .find(|(n, _, _)| *n == release)
                        .map(|(_, a, b)| (*a, *b))?;
                    compare_macos(v, current).is_le().then_some((v, spec))
                })
                .max_by(|a, b| compare_macos(a.0, b.0))
                .map(|(_, spec)| spec)
        });
    let Some((tag, sha, cellar)) = pick else {
        return;
    };
    rec.insert("bottle_checksum".into(), json!(sha));
    let cellar = cellar.clone().or_else(|| b.cellar.clone());
    if let Some(c) = cellar.filter(|c| c != ":any_skip_relocation") {
        rec.insert("bottle_cellar".into(), c);
    }
    if b.rebuild > 0 {
        rec.insert("bottle_rebuild".into(), json!(b.rebuild));
    }
    if let Some(u) = &b.root_url {
        rec.insert("bottle_root_url".into(), json!(u));
    }
    if Some(tag) != exact.as_ref() {
        rec.insert("bottle_tag".into(), json!(format!(":{tag}")));
    }
}

impl FormulaDef {
    /// The formula as a record in the shape of Homebrew's internal API
    /// (`desc`, `stable_version`, `stable_url_args`, `stable_dependencies`,
    /// `service_args`, `bottle_checksum`, ...). Paths use `$HOMEBREW_PREFIX`
    /// and `$HOMEBREW_CELLAR` placeholders. Two keys are extra: `bottle_root_url`
    /// (from `bottle do root_url ...`) and `incompatible` (a `depends_on` the host
    /// does not satisfy).
    pub fn to_api_record(&self) -> Json {
        self.record.clone()
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn source_url(&self) -> Option<&str> {
        self.url.as_deref()
    }

    pub fn source_sha256(&self) -> Option<&str> {
        self.sha256.as_deref()
    }

    /// The `version` stanza, or the version detected from the URL.
    pub fn version(&self) -> Option<&str> {
        self.version.as_deref()
    }

    pub fn has_install(&self) -> bool {
        self.has_install
    }

    fn interp<'a>(&'a self, ctx: &'a InstallContext) -> Result<Interp<'a>, Error> {
        let mut it = Interp::new(
            &self.host,
            &ctx.name,
            Dsl::Formula(Box::default()),
            Some(ctx),
        );
        it.files = self
            .files
            .iter()
            .map(|(p, body)| (p.clone(), body.as_slice()))
            .collect();
        it.file = self.files[0].0.clone();
        it.formula_class = self.formula_class.clone();
        let scope = Scope::root();
        it.eval_body(&self.files[0].1, &scope)
            .map_err(|f| f.into_error(0))?;
        Ok(it)
    }

    /// Run `def install` with `ctx.build_dir` as the working directory.
    /// Run `def install`. The caller applies the `stable_patches` of the
    /// record to the source first, as brew stages a formula.
    pub fn run_install(&self, ctx: &InstallContext) -> Result<(), Error> {
        self.run_method(ctx, "install")
    }

    /// Whether the formula defines `def fetch` (brew runs it with network
    /// access before `def install`, for example `go mod download`).
    pub fn has_fetch(&self) -> bool {
        self.has_fetch
    }

    /// Run `def fetch` in the build directory, if the formula has one.
    pub fn run_fetch(&self, ctx: &InstallContext) -> Result<(), Error> {
        if !self.has_fetch {
            return Ok(());
        }
        self.run_method(ctx, "fetch")
    }

    /// Whether the formula defines `def post_install` (the record also says
    /// so with `"post_install_defined": true`).
    pub fn has_post_install(&self) -> bool {
        self.has_post_install
    }

    /// Run `def post_install`, which Homebrew runs after the keg is linked.
    /// The working directory is `ctx.build_dir`. Does nothing if the formula
    /// has no `post_install`.
    pub fn run_post_install(&self, ctx: &InstallContext) -> Result<(), Error> {
        if !self.has_post_install {
            return Ok(());
        }
        self.run_method(ctx, "post_install")
    }

    fn run_method(&self, ctx: &InstallContext, method: &str) -> Result<(), Error> {
        let mut it = self.interp(ctx)?;
        let Some(m) = it.methods.get(method).cloned() else {
            return Err(Error::new(
                ErrorKind::Invalid,
                0,
                format!(
                    "`{}` defines no `{method}` method for this platform, so there is nothing to install",
                    self.name
                ),
            ));
        };
        let line = match &m {
            Method::Proc(c) => c.line,
            Method::Def(..) | Method::Reader(_) | Method::Writer(_) => 0,
        };
        it.call_user(method, m, Args::default(), line)
            .map(|_| ())
            .map_err(|f| f.into_error(line))
    }

    /// Evaluate `def caveats` with real paths. `None` when the formula has none.
    pub fn caveats(&self, ctx: &InstallContext) -> Result<Option<String>, Error> {
        let mut it = self.interp(ctx)?;
        let Some(m) = it.methods.get("caveats").cloned() else {
            return Ok(None);
        };
        let v = it
            .call_user("caveats", m, Args::default(), 0)
            .map_err(|f| f.into_error(0))?;
        let s = v.to_s();
        Ok((!s.is_empty()).then_some(s))
    }

    /// Names of `resource` blocks (extra downloads that ferment does not stage).
    /// The formula's resources for this platform (not those of `head do`).
    pub fn resources(&self) -> &[crate::ResourceSpec] {
        &self.resources
    }
}

fn kw_json<'a>(args: &Args<'a>) -> Json {
    args.kw.as_ref().map_or_else(|| json!({}), Value::to_json)
}

fn tags_json(v: &Value<'_>) -> Vec<String> {
    match v {
        Value::Sym(s) => vec![s.to_string()],
        Value::Array(a) => a.borrow().iter().map(Value::to_s).collect(),
        other => vec![other.to_s()],
    }
}

fn sorted_tags(mut tags: Vec<String>) -> Json {
    tags.sort_by_key(|t| {
        DEP_TAG_ORDER
            .iter()
            .position(|o| o == t)
            .unwrap_or(DEP_TAG_ORDER.len())
    });
    let tags: Vec<Json> = tags.into_iter().map(|t| json!(format!(":{t}"))).collect();
    if tags.len() == 1 {
        tags.into_iter().next().expect("one tag")
    } else {
        Json::Array(tags)
    }
}

impl<'a> Interp<'a> {
    fn fstate(&mut self) -> &mut FormulaState<'a> {
        match &mut self.dsl {
            Dsl::Formula(s) => s,
            _ => unreachable!("formula state outside a formula"),
        }
    }

    /// `version` (without revision) as the formula currently sees it.
    pub(crate) fn current_version(&self) -> String {
        if let Some(ctx) = self.install {
            return ctx.version.clone();
        }
        let Dsl::Formula(st) = &self.dsl else {
            return String::new();
        };
        st.version
            .clone()
            // brew's `Version.detect(url, tag:)` parses a git `tag:` instead.
            .or_else(|| {
                st.url.as_ref().and_then(|(u, specs)| {
                    let tag = specs.get(":tag").and_then(Json::as_str);
                    version_from_url(tag.unwrap_or(u))
                })
            })
            .unwrap_or_default()
    }

    fn keg_root(&self) -> PathBuf {
        // Inside `service do`, `bin` and friends point at `opt_prefix`.
        if matches!(self.collector, Collector::Service(_)) {
            return self.prefix.join("opt").join(&self.name);
        }
        match self.install {
            Some(ctx) => ctx.keg.clone(),
            None => {
                let revision = match &self.dsl {
                    Dsl::Formula(st) => st.revision,
                    _ => 0,
                };
                let v = self.current_version();
                let pkg = if revision > 0 {
                    format!("{v}_{revision}")
                } else {
                    v
                };
                self.cellar.join(&self.name).join(pkg)
            }
        }
    }

    fn formula_path(&self, name: &str) -> Option<PathBuf> {
        let opt = self.prefix.join("opt").join(&self.name);
        let keg = || self.keg_root();
        Some(match name {
            "prefix" => keg(),
            "bin" | "sbin" | "lib" | "libexec" | "include" | "share" => keg().join(name),
            "frameworks" => keg().join("Frameworks"),
            "kext_prefix" => keg().join("Library/Extensions"),
            "pkgshare" => keg().join("share").join(&self.name),
            "doc" => keg().join("share/doc").join(&self.name),
            "info" => keg().join("share/info"),
            "man" => keg().join("share/man"),
            "man1" | "man2" | "man3" | "man4" | "man5" | "man6" | "man7" | "man8" => {
                keg().join("share/man").join(name)
            }
            "elisp" => keg().join("share/emacs/site-lisp").join(&self.name),
            "bash_completion" => keg().join("etc/bash_completion.d"),
            "zsh_completion" | "zsh_function" => keg().join("share/zsh/site-functions"),
            "fish_completion" => keg().join("share/fish/vendor_completions.d"),
            "fish_function" => keg().join("share/fish/vendor_functions.d"),
            "pwsh_completion" => keg().join("share/pwsh/completions"),
            "etc" => self.prefix.join("etc"),
            "pkgetc" => self.prefix.join("etc").join(&self.name),
            "var" => self.prefix.join("var"),
            "opt_prefix" => opt,
            "opt_bin" | "opt_sbin" | "opt_lib" | "opt_libexec" | "opt_include" | "opt_share" => {
                opt.join(&name[4..])
            }
            "opt_pkgshare" => opt.join("share").join(&self.name),
            "opt_elisp" => opt.join("share/emacs/site-lisp").join(&self.name),
            "opt_frameworks" => opt.join("Frameworks"),
            "buildpath" if self.install.is_some() => self.install.map(|c| c.build_dir.clone())?,
            _ => return None,
        })
    }

    pub(crate) fn formula_fn(
        &mut self,
        name: &str,
        args: &mut Args<'a>,
        line: usize,
        _scope: &Shared<Scope<'a>>,
    ) -> Option<R<'a>> {
        if matches!(self.collector, Collector::Service(_))
            && let Some(r) = self.service_fn(name, args, line)
        {
            return Some(r);
        }
        if matches!(self.collector, Collector::Bottle(_)) {
            return Some(self.bottle_fn(name, args, line));
        }
        if let Collector::Resource(spec) = &mut self.collector {
            let text = args.pos.first().map(Value::to_s);
            match (name, text) {
                ("url", Some(url)) => {
                    spec.url = url;
                    spec.using = args.kw("using").map(|v| match v {
                        Value::Sym(s) => format!(":{s}"),
                        other => other.to_s(),
                    });
                    spec.tag = args.kw("tag").map(|v| v.to_s());
                    spec.branch = args.kw("branch").map(|v| v.to_s());
                    spec.revision = args.kw("revision").map(|v| v.to_s());
                }
                ("sha256", Some(sum)) => spec.sha256 = Some(sum),
                ("version", Some(version)) => spec.version = version,
                ("mirror" | "livecheck", _) => {}
                _ if name.starts_with("on_") => return None,
                _ => {
                    spec.unsupported.get_or_insert_with(|| {
                        format!("`{name}` inside `resource do` (line {line})")
                    });
                }
            }
            return Some(Ok(Value::Nil));
        }
        if let Collector::Patch(fields) = &mut self.collector {
            let value = match name {
                "url" | "sha256" | "directory" | "file" => {
                    args.pos.first().map(|v| json!(v.to_s()))
                }
                // CVE identifiers: metadata only.
                "resolves" => {
                    let list = fields
                        .entry("resolves")
                        .or_insert_with(|| Json::Array(Vec::new()));
                    if let Json::Array(items) = list {
                        items.extend(args.pos.iter().map(|v| json!(v.to_s())));
                    }
                    return Some(Ok(Value::Nil));
                }
                // `type :libtool`: brew shows it with dashes.
                "type" => args.pos.first().map(|v| json!(v.to_s().replace('_', "-"))),
                "apply" => Some(Json::Array(
                    args.pos.iter().map(|v| json!(v.to_s())).collect(),
                )),
                _ => None,
            };
            return Some(match value {
                Some(value) => {
                    fields.insert(name.to_owned(), value);
                    Ok(Value::Nil)
                }
                None => Err(unsupported(
                    line,
                    &format!("`{name}` inside `patch do`"),
                    "url, sha256, directory, apply, type",
                )),
            });
        }
        if let Some(p) = self.formula_path(name) {
            return Some(Ok(Value::path(p)));
        }
        if let Some(r) = self.formula_stanza(name, args, line) {
            return Some(r);
        }
        self.install_fn(name, args, line)
    }

    fn formula_stanza(&mut self, name: &str, args: &mut Args<'a>, line: usize) -> Option<R<'a>> {
        let arg0 = args.pos.first().cloned();
        let text0 = |me: &Self| -> Result<String, Flow<'a>> {
            match &arg0 {
                Some(v) => me.text(v, line, &format!("the argument of `{name}`")),
                None => Err(invalid(line, format!("`{name}` needs an argument"))),
            }
        };
        let r: Result<Option<Value<'a>>, Flow<'a>> = (|| {
            match name {
                "desc" | "homepage" => {
                    if arg0.is_none() {
                        let st = self.fstate();
                        let v = if name == "desc" {
                            st.desc.clone()
                        } else {
                            st.homepage.clone()
                        };
                        return Ok(Some(v.map_or(Value::Nil, Value::str)));
                    }
                    let t = text0(self)?;
                    let st = self.fstate();
                    if name == "desc" {
                        st.desc = Some(t)
                    } else {
                        st.homepage = Some(t)
                    }
                }
                "version" => {
                    if arg0.is_none() {
                        return Ok(Some(Value::Version(Rc::from(
                            self.current_version().as_str(),
                        ))));
                    }
                    let t = text0(self)?;
                    if self.fstate().in_head {
                        // `head do version "1.2pre" end`: brew's head version.
                        self.fstate().head_version = Some(t);
                    } else {
                        self.fstate().version = Some(t);
                    }
                }
                "url" => {
                    let u = text0(self)?;
                    let mut specs = Map::new();
                    for (k, v) in args.kw_pairs() {
                        specs.insert(format!(":{}", k.to_s()), v.to_json());
                    }
                    let st = self.fstate();
                    if st.in_head {
                        st.head = Some(if specs.is_empty() {
                            json!([u])
                        } else {
                            json!([u, specs])
                        });
                    } else {
                        st.url = Some((u, Json::Object(specs)));
                    }
                }
                "sha256" => {
                    let t = text0(self)?;
                    let st = self.fstate();
                    if !st.in_head {
                        st.sha256 = Some(t);
                    }
                }
                "mirror" => {}
                "head" => {
                    if let Some(blk) = args.block.take() {
                        let st = self.fstate();
                        let patches = st.patch_list.len();
                        st.in_head = true;
                        st.spec = Spec::Head;
                        let r = self.yield_block(&blk, Vec::new(), line);
                        let st = self.fstate();
                        st.in_head = false;
                        st.spec = Spec::Both;
                        // Head patches are not the stable spec's.
                        st.patch_list.truncate(patches);
                        r?;
                    } else {
                        let u = text0(self)?;
                        let mut specs = Map::new();
                        for (k, v) in args.kw_pairs() {
                            specs.insert(format!(":{}", k.to_s()), v.to_json());
                        }
                        self.fstate().head = Some(if specs.is_empty() {
                            json!([u])
                        } else {
                            json!([u, specs])
                        });
                    }
                }
                "stable" => {
                    if let Some(blk) = args.block.take() {
                        self.fstate().spec = Spec::Stable;
                        let r = self.yield_block(&blk, Vec::new(), line);
                        self.fstate().spec = Spec::Both;
                        r?;
                    }
                }
                "license" => {
                    let v = match (&arg0, &args.kw) {
                        (Some(v), _) => v.to_json(),
                        (None, Some(kw)) => kw.to_json(),
                        (None, None) => {
                            return Err(invalid(
                                line,
                                "`license` needs an SPDX identifier or `any_of:`/`all_of:`",
                            ));
                        }
                    };
                    self.fstate().license = Some(v);
                }
                "revision" | "version_scheme" | "compatibility_version" => {
                    let Some(Value::Int(n)) = arg0 else {
                        return Err(invalid(line, format!("`{name}` needs an integer")));
                    };
                    let st = self.fstate();
                    match name {
                        "revision" => st.revision = n,
                        "version_scheme" => st.version_scheme = n,
                        _ => st.compatibility_version = Some(n),
                    }
                }
                "depends_on" => self.depends_on(args, line)?,
                "uses_from_macos" => {
                    let mut entry: Vec<Json> = Vec::new();
                    let since = args.kw("since").map(|v| v.to_json());
                    match &arg0 {
                        Some(v) => {
                            let n = self.text(v, line, "the dependency of `uses_from_macos`")?;
                            match since {
                                Some(s) => entry.extend([json!(n), json!({":since": s})]),
                                None => entry.push(json!(n)),
                            }
                        }
                        None => {
                            let mut obj = Map::new();
                            for (k, v) in args.kw_pairs() {
                                if matches!(&k, Value::Sym(s) if &**s == "since") {
                                    continue;
                                }
                                obj.insert(k.to_s(), sorted_tags(tags_json(&v)));
                            }
                            if let Some(s) = since {
                                obj.insert(":since".into(), s);
                            }
                            entry.push(Json::Object(obj));
                        }
                    }
                    let st = self.fstate();
                    st.uses_from_macos.push((st.spec, Json::Array(entry)));
                }
                "conflicts_with" => {
                    let because = args.kw("because").map(|v| v.to_json());
                    for v in &args.pos {
                        let n = self.text(v, line, "a formula name in `conflicts_with`")?;
                        let entry = match &because {
                            Some(b) => json!([n, {":because": b}]),
                            None => json!([n]),
                        };
                        self.fstate().conflicts.push(entry);
                    }
                }
                "keg_only" => {
                    let v = Json::Array(args.pos.iter().map(Value::to_json).collect());
                    self.fstate().keg_only = Some(v);
                }
                "deprecate!" => {
                    let v = kw_json(args);
                    self.fstate().deprecate = Some(v);
                }
                "disable!" => {
                    let v = kw_json(args);
                    self.fstate().disable = Some(v);
                }
                "link_overwrite" => {
                    let paths: Vec<Json> = args.pos.iter().map(Value::to_json).collect();
                    self.fstate().link_overwrite.extend(paths);
                }
                "pour_bottle?" => {
                    if args.kw.is_some() {
                        let v = kw_json(args);
                        self.fstate().pour_bottle = Some(v);
                    }
                }
                "bottle" => {
                    if let Some(blk) = args.block.take() {
                        let saved = std::mem::replace(
                            &mut self.collector,
                            Collector::Bottle(BottleState::default()),
                        );
                        let r = self.yield_block(&blk, Vec::new(), line);
                        let Collector::Bottle(b) = std::mem::replace(&mut self.collector, saved)
                        else {
                            unreachable!("bottle collector")
                        };
                        r?;
                        self.fstate().bottle = Some(b);
                    }
                }
                "service" => match args.block.take() {
                    Some(BlockArg::Closure(c)) => self.fstate().service = Some(c),
                    _ => return Err(invalid(line, "`service` needs a `do ... end` block")),
                },
                "resource" => {
                    let n = text0(self)?;
                    let Some(blk) = args.block.take() else {
                        // `resource("name")` inside `def install`.
                        if self
                            .install
                            .is_some_and(|ctx| ctx.resources.iter().any(|r| r.spec.name == n))
                        {
                            return Ok(Some(Value::Resource(n.into())));
                        }
                        return Err(invalid(
                            line,
                            format!(
                                "the formula has no resource named {n:?} for this platform; check the name in `resource(...)`"
                            ),
                        ));
                    };
                    let saved = std::mem::replace(
                        &mut self.collector,
                        Collector::Resource(crate::ResourceSpec {
                            name: n.clone(),
                            ..Default::default()
                        }),
                    );
                    let r = self.yield_block(&blk, Vec::new(), line);
                    let Collector::Resource(mut spec) =
                        std::mem::replace(&mut self.collector, saved)
                    else {
                        unreachable!("resource collector")
                    };
                    r?;
                    if spec.version.is_empty() {
                        spec.version =
                            crate::value::version_from_url(&spec.url).unwrap_or_default();
                    }
                    if self.fstate().spec != Spec::Head && !spec.url.is_empty() {
                        self.fstate().resources.push(spec);
                    }
                }
                "resources" if args.pos.is_empty() && self.install.is_some() => {
                    let all = self
                        .install
                        .map(|ctx| {
                            ctx.resources
                                .iter()
                                .map(|r| Value::Resource(r.spec.name.as_str().into()))
                                .collect()
                        })
                        .unwrap_or_default();
                    return Ok(Some(Value::array(all)));
                }
                "patch" => {
                    // `patch :p0, :DATA`, `patch "inline"`, `patch :p0 do url ...; sha256 ... end`.
                    let strip = match args.pos.first() {
                        Some(Value::Sym(s)) if s.starts_with('p') => s.to_string(),
                        _ => "p1".to_string(),
                    };
                    let mut entry = Map::new();
                    entry.insert("strip".into(), json!(strip));
                    if let Some(blk) = args.block.take() {
                        let saved =
                            std::mem::replace(&mut self.collector, Collector::Patch(Map::new()));
                        let r = self.yield_block(&blk, Vec::new(), line);
                        let Collector::Patch(fields) =
                            std::mem::replace(&mut self.collector, saved)
                        else {
                            unreachable!("patch collector")
                        };
                        r?;
                        entry.extend(fields);
                        // brew: `resolves` ids plus CVEs in the url and apply
                        // file names, each with its type.
                        let mut ids: Vec<String> = entry
                            .remove("resolves")
                            .and_then(|v| v.as_array().cloned())
                            .unwrap_or_default()
                            .iter()
                            .filter_map(|v| v.as_str().map(str::to_owned))
                            .collect();
                        let mut texts: Vec<String> = Vec::new();
                        if let Some(url) = entry.get("url").and_then(Json::as_str) {
                            texts.push(url.to_owned());
                        }
                        if let Some(Json::Array(files)) = entry.get("apply") {
                            texts
                                .extend(files.iter().filter_map(|f| f.as_str().map(str::to_owned)));
                        }
                        if let Some(file) = entry.get("file").and_then(Json::as_str) {
                            texts.push(file.to_owned());
                        }
                        let cve =
                            regex::Regex::new(r"(?i)CVE-?(\d{4})-(\d{4,})").expect("CVE pattern");
                        for text in &texts {
                            for caps in cve.captures_iter(text) {
                                ids.push(format!("CVE-{}-{}", &caps[1], &caps[2]));
                            }
                        }
                        let mut unique: Vec<String> = Vec::new();
                        for id in ids {
                            if !unique.contains(&id) {
                                unique.push(id);
                            }
                        }
                        if !unique.is_empty() {
                            let security = regex::Regex::new(
                                r"\ACVE-\d{4}-\d{4,}\z|\AGHSA(-[23456789cfghjmpqrvwx]{4}){3}\z|\AOSV-\d{4}-\d+\z",
                            )
                            .expect("security id pattern");
                            let list: Vec<Json> = unique
                                .iter()
                                .map(|id| {
                                    let kind = if security.is_match(id) {
                                        "security"
                                    } else {
                                        "defect"
                                    };
                                    json!({"type": kind, "id": id})
                                })
                                .collect();
                            entry.insert("resolves".into(), Json::Array(list));
                        }
                    } else {
                        entry.insert("data".into(), json!(true));
                        // `patch "diff text"` and `patch :p0, "diff text"` carry the
                        // patch itself (brew's StringPatch); `:DATA` reads `__END__`.
                        let text = args.pos.iter().find_map(|v| match v {
                            Value::Str(text) => Some(text.to_string()),
                            _ => None,
                        });
                        if let Some(text) = text {
                            entry.insert("content".into(), json!(text));
                        }
                    }
                    // A `patch do` with no url or file for this platform (its url is
                    // inside `on_macos` on Linux) is no patch, as in brew.
                    let block_without_source = !entry.contains_key("data")
                        && !entry.contains_key("url")
                        && !entry.contains_key("file");
                    if !block_without_source {
                        let st = self.fstate();
                        st.patches += 1;
                        st.patch_list.push(Json::Object(entry));
                    }
                }
                "skip_clean" => {
                    // Keg-relative paths (or `:la`) brew's cleaner leaves alone.
                    let paths: Vec<Json> = args.pos.iter().map(Value::to_json).collect();
                    self.fstate().skip_clean.extend(paths);
                }
                "no_autobump!" => {
                    let because = args
                        .kw("because")
                        .map(|v| v.to_json())
                        .unwrap_or(Json::Null);
                    self.fstate().no_autobump = Some(json!({":because": because}));
                }
                "option" => {
                    let flag = text0(self)?;
                    let description = args.pos.get(1).map(Value::to_s).unwrap_or_default();
                    let st = self.fstate();
                    let flag = format!("--{flag}");
                    if !st.option_flags().contains(&flag) {
                        st.options
                            .push(json!({"option": flag, "description": description}));
                    }
                }
                "livecheck" => {
                    // Only `skip` matters (`skip_livecheck` in `info --json=v2`).
                    if let Some(BlockArg::Closure(c)) = &args.block
                        && c.body.iter().any(|node| {
                            matches!(&node.kind, crate::ast::Kind::Call { recv: None, name, .. } if name == "skip")
                        })
                    {
                        self.fstate().skip_livecheck = true;
                    }
                }
                "post_install_steps" => {
                    let Some(blk) = args.block.take() else {
                        return Err(unsupported(
                            line,
                            "`post_install_steps` without a block",
                            "`post_install_steps do ... end`",
                        ));
                    };
                    let steps = self.collect_steps(&blk, crate::steps::FORMULA_DEFAULTS, line)?;
                    self.fstate().post_install_steps.extend(steps);
                }
                "define_method" => {
                    let n = text0(self)?;
                    match args.block.take() {
                        Some(BlockArg::Closure(c)) => {
                            self.methods.insert(n, Method::Proc(c));
                        }
                        _ => {
                            return Err(invalid(
                                line,
                                "`define_method` needs a `do ... end` block",
                            ));
                        }
                    }
                }
                "test"
                | "plist_options"
                | "deprecated_option"
                | "fails_with"
                | "cxxstdlib_check"
                | "env"
                | "allow_network_access!"
                | "deny_network_access!"
                | "needs"
                | "include"
                | "extend"
                | "private"
                | "delegate"
                | "sig"
                | "abstract!"
                | "interface!"
                | "sealed!"
                | "pypi_packages"
                | "private_constant"
                | "protected"
                | "public"
                | "preserve_rpath"
                | "link_overwrite?"
                | "bottle_prefix"
                | "autobump?" => {}
                // In a class method or module function, `name` is the class name.
                "name" if matches!(self.receiver, Receiver::FormulaClass | Receiver::Module(_)) => {
                    let class = match &self.receiver {
                        Receiver::Module(module) => module.to_string(),
                        _ => self.fstate().class_name.clone().unwrap_or_default(),
                    };
                    return Ok(Some(Value::str(class)));
                }
                "name" | "full_name" => return Ok(Some(Value::str(&self.name))),
                // brew 7's canonical launchd and systemd names (`Homebrew::Service`).
                "plist_name" | "service_name" => {
                    return Ok(Some(Value::str(format!("sh.brew.{}", self.name))));
                }
                "pkg_version" => {
                    let rev = self.fstate().revision;
                    let v = self.current_version();
                    return Ok(Some(Value::str(if rev > 0 {
                        format!("{v}_{rev}")
                    } else {
                        v
                    })));
                }
                "caveats" => {}
                _ => return Ok(None),
            }
            Ok(Some(Value::Nil))
        })();
        r.transpose()
    }

    fn depends_on(&mut self, args: &Args<'a>, line: usize) -> Result<(), Flow<'a>> {
        for v in &args.pos {
            match v {
                Value::Str(n) => {
                    let n = json!(n.to_string());
                    let st = self.fstate();
                    if !st.deps.iter().any(|(_, known)| *known == n) {
                        st.deps.push((st.spec, n));
                    }
                }
                Value::Sym(s) => {
                    match &**s {
                        "linux" if self.is_mac() => {
                            self.fstate().incompatible.push("needs Linux".into())
                        }
                        "macos" if !self.is_mac() => {
                            self.fstate().incompatible.push("needs macOS".into())
                        }
                        _ => {}
                    }
                    let st = self.fstate();
                    st.deps.push((st.spec, json!(format!(":{s}"))));
                }
                // A requirement class of the tap, named as brew's `Requirement#name`.
                Value::Class(class) => {
                    let name = requirement_name(class);
                    let st = self.fstate();
                    st.deps.push((st.spec, json!(format!(":{name}"))));
                }
                other => {
                    return Err(invalid(
                        line,
                        format!(
                            "`depends_on` needs a formula name or a requirement symbol, not {}",
                            other.inspect()
                        ),
                    ));
                }
            }
        }
        for (k, v) in args.kw_pairs() {
            match &k {
                Value::Str(n) => {
                    let tags = sorted_tags(tags_json(&v));
                    let has = |tag: &str| tags.to_string().contains(&format!("\":{tag}\""));
                    let short = n.rsplit('/').next().unwrap_or(n).to_string();
                    let option = if has("optional") {
                        Some((
                            format!("--with-{short}"),
                            format!("Build with {short} support"),
                        ))
                    } else if has("recommended") {
                        Some((
                            format!("--without-{short}"),
                            format!("Build without {short} support"),
                        ))
                    } else {
                        None
                    };
                    let st = self.fstate();
                    if let Some((option, description)) = option
                        && !st.option_flags().contains(&option)
                    {
                        st.options
                            .push(json!({"option": option, "description": description}));
                    }
                    st.deps.push((st.spec, json!({ n.to_string(): tags })));
                }
                Value::Sym(_) | Value::Class(_) => {
                    let req: Rc<str> = match &k {
                        Value::Class(class) => requirement_name(class).into(),
                        other => other.to_s().into(),
                    };
                    let mut values: Vec<Value<'a>> = match &v {
                        Value::Array(a) => a.borrow().clone(),
                        other => vec![other.clone()],
                    };
                    match &*req {
                        "macos" | "maximum_macos" => {
                            if let Some(Value::Sym(rel)) = values.first()
                                && let Some(want) = crate::value::macos_release(rel)
                                && self.is_mac()
                            {
                                let current = self.host.macos_version.unwrap_or((0, 0));
                                let ok = if &*req == "macos" {
                                    compare_macos(current, want).is_ge()
                                } else {
                                    compare_macos(current, want).is_le()
                                };
                                if !ok {
                                    self.fstate()
                                        .incompatible
                                        .push(format!("needs macOS {req} {rel}"));
                                }
                            }
                        }
                        "arch" => {
                            let want = values.first().map(Value::to_s).unwrap_or_default();
                            let have_arm = self.is_arm();
                            let ok = match want.as_str() {
                                "arm64" | "arm" => have_arm,
                                "x86_64" | "intel" => !have_arm,
                                _ => true,
                            };
                            if !ok {
                                self.fstate().incompatible.push(format!("needs {want}"));
                            }
                        }
                        _ => {}
                    }
                    let list: Vec<Json> = values.drain(..).map(|x| x.to_json()).collect();
                    let st = self.fstate();
                    st.deps.push((st.spec, json!({ format!(":{req}"): list })));
                }
                other => {
                    return Err(invalid(
                        line,
                        format!(
                            "`depends_on` key {} is neither a formula name nor a requirement",
                            other.inspect()
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    /// Install-time helpers callable without a receiver.
    fn install_fn(&mut self, name: &str, args: &mut Args<'a>, line: usize) -> Option<R<'a>> {
        const NAMES: &[&str] = &[
            "system",
            "safe_system",
            "quiet_system",
            "inreplace",
            "generate_completions_from_executable",
            "with_env",
            "which",
            "`",
            "virtualenv_create",
            "virtualenv_install_with_resources",
            "detected_node_shebang",
            "detected_python_shebang",
            "rewrite_shebang",
            "shell_output",
            "pipe_output",
            "testpath",
            "assert_match",
            "assert_predicate",
            "assert_equal",
            "assert_path_exists",
        ];
        let std_args = name.starts_with("std_") && name.ends_with("_args");
        if !NAMES.contains(&name) && !std_args && !crate::fsops::FILEUTILS.contains(&name) {
            return None;
        }
        // These change files; loading a formula must never run them.
        if matches!(
            name,
            "rewrite_shebang"
                | "inreplace"
                | "virtualenv_create"
                | "virtualenv_install_with_resources"
                | "generate_completions_from_executable"
        ) && let Err(error) = self.require_install(line, &format!("`{name}`"))
        {
            return Some(Err(error));
        }
        let args = std::mem::take(args);
        Some(match name {
            "system" | "safe_system" | "quiet_system" => (|| {
                let (_, ok) = self.run_command(&args.all(), &[], false, line)?;
                if !ok && name != "quiet_system" {
                    let shown: Vec<String> = args
                        .pos
                        .iter()
                        .filter(|v| !matches!(v, Value::Hash(_)))
                        .map(Value::to_s)
                        .collect();
                    return Err(crate::interp::fail(
                        ErrorKind::Command,
                        line,
                        format!("`{}` failed", shown.join(" ")),
                    ));
                }
                Ok(Value::Bool(ok))
            })(),
            "inreplace" => self.inreplace(args, line),
            "generate_completions_from_executable" => {
                let dirs = [
                    "bash_completion",
                    "zsh_completion",
                    "fish_completion",
                    "pwsh_completion",
                ]
                .map(|n| self.formula_path(n).expect("completion dir"));
                let bins = ["bin", "sbin"].map(|n| self.formula_path(n).expect("bin dir"));
                self.generate_completions(args, dirs, bins, line)
            }
            "mkdir" if args.block.is_some() => (|| {
                let dir = args.pos.first().cloned().unwrap_or(Value::Nil);
                self.fileutils(
                    "mkdir_p",
                    Args {
                        pos: vec![dir.clone()],
                        ..Args::default()
                    },
                    line,
                )
                .expect("mkdir_p")?;
                self.fileutils(
                    "cd",
                    Args {
                        pos: vec![dir],
                        block: args.block.clone(),
                        ..Args::default()
                    },
                    line,
                )
                .expect("cd")
            })(),
            // brew's Utils::Shebang: a rewrite is [regex, max length, replacement].
            "detected_node_shebang" | "detected_python_shebang" => (|| {
                let node = name == "detected_node_shebang";
                let deps: Vec<String> = self
                    .runtime_dep_names()
                    .into_iter()
                    .filter(|n| {
                        if node {
                            n == "node" || n.starts_with("node@")
                        } else {
                            n == "python" || n == "python3" || n.starts_with("python@")
                        }
                    })
                    .collect();
                let [dep] = deps.as_slice() else {
                    return Err(invalid(
                        line,
                        format!(
                            "{name}: the formula must depend on exactly one {} formula (it depends on {})",
                            if node { "Node" } else { "Python" },
                            if deps.is_empty() {
                                "none".to_owned()
                            } else {
                                deps.join(", ")
                            }
                        ),
                    ));
                };
                let opt_bin = self.prefix.join("opt").join(dep).join("bin");
                let (regex, max, program) = if node {
                    (
                        r"\A#! ?(?:/usr/bin/(?:env )?)?node( |$)",
                        21,
                        opt_bin.join("node"),
                    )
                } else {
                    let version = dep.strip_prefix("python@").unwrap_or("3");
                    (
                        r"\A#! ?(?:/usr/bin/(?:env )?)?python(?:[23](?:\.\d{1,2})?)?( |$)",
                        28,
                        opt_bin.join(format!("python{version}")),
                    )
                };
                Ok(Value::array(vec![
                    Value::Regex(regex.into()),
                    Value::Int(max),
                    Value::str(format!("{}\\1", program.display())),
                ]))
            })(),
            "rewrite_shebang" => (|| {
                let mut pos = args.pos.iter();
                let info = match pos.next() {
                    Some(Value::Array(items)) if items.borrow().len() == 3 => {
                        items.borrow().clone()
                    }
                    _ => {
                        return Err(invalid(
                            line,
                            "`rewrite_shebang` needs detected_node_shebang or detected_python_shebang first",
                        ));
                    }
                };
                let Value::Regex(regex) = &info[0] else {
                    return Err(invalid(line, "`rewrite_shebang` got a malformed rewrite"));
                };
                let max = match &info[1] {
                    Value::Int(n) => *n as usize,
                    _ => 64,
                };
                let replacement = format!("#!{}", info[2].to_s());
                let re = self.regex(regex, line)?;
                let mut files: Vec<PathBuf> = Vec::new();
                for value in pos {
                    match value {
                        Value::Array(items) => files.extend(
                            items
                                .borrow()
                                .iter()
                                .map(|v| self.abs(std::path::Path::new(&v.to_s()))),
                        ),
                        other => files.push(self.abs(std::path::Path::new(&other.to_s()))),
                    }
                }
                for file in files {
                    let Ok(text) = std::fs::read_to_string(&file) else {
                        continue;
                    };
                    let head: String = text.chars().take(max).collect();
                    if !re.is_match(&head) {
                        continue;
                    }
                    let new = crate::ruby_replace(&re, &text, &replacement, true);
                    let mode = std::fs::metadata(&file).map(|m| m.permissions());
                    std::fs::write(&file, new).map_err(|e| {
                        crate::interp::fail(
                            ErrorKind::Io,
                            line,
                            format!("rewrite the shebang of {}: {e}", file.display()),
                        )
                    })?;
                    if let Ok(mode) = mode {
                        let _ = std::fs::set_permissions(&file, mode);
                    }
                }
                Ok(Value::Nil)
            })(),
            "virtualenv_create" => (|| {
                let root = args.pos.first().map(Value::to_s).ok_or_else(|| {
                    invalid(line, "`virtualenv_create` needs the virtualenv directory, for example `virtualenv_create(libexec, \"python3.13\")`")
                })?;
                let python = args
                    .pos
                    .get(1)
                    .map_or_else(|| "python".to_owned(), Value::to_s);
                let system_site = args.kw("system_site_packages").is_none_or(|v| v.truthy());
                let without_pip = args.kw("without_pip").is_none_or(|v| v.truthy());
                self.virtualenv_create(PathBuf::from(root), python, system_site, without_pip, line)
            })(),
            "virtualenv_install_with_resources" => (|| {
                let python = match args.kw("using").filter(|v| !matches!(v, Value::Nil)) {
                    Some(using) => using.to_s(),
                    None => {
                        let wanted: Vec<String> = self
                            .runtime_dep_names()
                            .into_iter()
                            .filter(|n| {
                                matches!(n.as_str(), "python" | "python3" | "pypy" | "pypy3")
                                    || n.starts_with("python@")
                            })
                            .collect();
                        match wanted.as_slice() {
                            [one] if one == "python" => "python3".to_owned(),
                            [one] => one.clone(),
                            [] => {
                                return Err(invalid(
                                    line,
                                    format!(
                                        "{} does not depend on a Python formula, so `virtualenv_install_with_resources` cannot pick one; the formula must depend on python@3.x or pass `using:`",
                                        self.name
                                    ),
                                ));
                            }
                            _ => {
                                return Err(invalid(
                                    line,
                                    format!(
                                        "{} depends on several Python formulae ({}); the formula must pass `using:`",
                                        self.name,
                                        wanted.join(", ")
                                    ),
                                ));
                            }
                        }
                    }
                };
                let names = |key: &str| -> Vec<String> {
                    match args.kw(key) {
                        Some(Value::Array(items)) => {
                            items.borrow().iter().map(Value::to_s).collect()
                        }
                        Some(Value::Nil) | None => Vec::new(),
                        Some(other) => vec![other.to_s()],
                    }
                };
                let (without, start, end) =
                    (names("without"), names("start_with"), names("end_with"));
                let all: Vec<String> = self
                    .install
                    .map(|ctx| ctx.resources.iter().map(|r| r.spec.name.clone()).collect())
                    .unwrap_or_default();
                for name in without.iter().chain(&start).chain(&end) {
                    if !all.contains(name) {
                        return Err(invalid(
                            line,
                            format!(
                                "Resource \"{name}\" is not defined in formula or is already used."
                            ),
                        ));
                    }
                }
                let middle = all
                    .iter()
                    .filter(|n| !without.contains(n) && !start.contains(n) && !end.contains(n))
                    .cloned();
                let ordered: Vec<Value<'a>> = start
                    .iter()
                    .cloned()
                    .chain(middle)
                    .chain(end.iter().cloned())
                    .map(|n| Value::Resource(n.as_str().into()))
                    .collect();
                let link_manpages = args.kw("link_manpages").is_none_or(|v| v.truthy());
                let root = self.formula_path("libexec").expect("libexec");
                let system_site = args.kw("system_site_packages").is_none_or(|v| v.truthy());
                let without_pip = args.kw("without_pip").is_none_or(|v| v.truthy());
                let venv = self.virtualenv_create(
                    root,
                    python.replace('@', ""),
                    system_site,
                    without_pip,
                    line,
                )?;
                let Value::Venv(state) = &venv else {
                    unreachable!("venv")
                };
                let state = state.clone();
                self.venv_method(
                    &state.0,
                    &state.1,
                    "pip_install",
                    Args {
                        pos: vec![Value::array(ordered)],
                        ..Args::default()
                    },
                    line,
                )?;
                let buildpath = Value::path(self.cwd.clone());
                self.venv_method(
                    &state.0,
                    &state.1,
                    "pip_install_and_link",
                    Args {
                        pos: vec![buildpath],
                        kw: Some(Value::hash(vec![(
                            Value::Sym("link_manpages".into()),
                            Value::Bool(link_manpages),
                        )])),
                        ..Args::default()
                    },
                    line,
                )?;
                Ok(venv)
            })(),
            "with_env" => (|| {
                let Some(blk) = args.block.clone() else {
                    return Err(invalid(line, "`with_env` needs a block"));
                };
                let saved = self.env.clone();
                for (k, v) in args.kw_pairs().into_iter().chain(match args.pos.first() {
                    Some(Value::Hash(h)) => h.borrow().clone(),
                    _ => Vec::new(),
                }) {
                    self.env_set(k.to_s(), v.to_s());
                }
                let r = self.yield_block(&blk, Vec::new(), line);
                self.env = saved;
                r
            })(),
            "which" => {
                let prog = args.pos.first().map(Value::to_s).unwrap_or_default();
                let path = self.env_get("PATH").unwrap_or_default();
                Ok(path
                    .split(':')
                    .map(|d| PathBuf::from(d).join(&prog))
                    .find(|p| p.is_file())
                    .map_or(Value::Nil, Value::path))
            }
            "shell_output" | "pipe_output" | "`" => (|| {
                let cmd = args.pos.first().map(Value::to_s).unwrap_or_default();
                let (out, _) =
                    self.run_command(&[Value::str(format!("{cmd} "))], &[], true, line)?;
                Ok(Value::str(out))
            })(),
            "testpath" | "assert_match" | "assert_predicate" | "assert_equal"
            | "assert_path_exists" => Err(unsupported(
                line,
                &format!("`{name}` (a test helper) outside `test do`"),
                "",
            )),
            n if n.starts_with("std_") && n.ends_with("_args") => self.std_args(name, &args, line),
            _ => return self.fileutils(name, args, line),
        })
    }

    /// Methods of `resource("name")`: `stage` (with a block, or into a
    /// directory), `name`, `url`, `version`, `cached_download`, `fetch`.
    pub(crate) fn resource_method(
        &mut self,
        name: &str,
        method: &str,
        args: Args<'a>,
        line: usize,
    ) -> R<'a> {
        let Some(staged) = self
            .install
            .and_then(|ctx| ctx.resources.iter().find(|r| r.spec.name == name))
            .cloned()
        else {
            return Err(invalid(
                line,
                format!("the resource {name:?} was not downloaded"),
            ));
        };
        match method {
            "name" | "to_s" => Ok(Value::str(staged.spec.name.as_str())),
            "url" => Ok(Value::str(staged.spec.url.as_str())),
            "version" => Ok(Value::Version(staged.spec.version.as_str().into())),
            "cached_download" | "fetch" => Ok(Value::path(staged.archive.clone())),
            "stage" | "unpack" => {
                let io = |what: String, error: std::io::Error| {
                    crate::interp::fail(ErrorKind::Io, line, format!("{what}: {error}"))
                };
                let target = match args.pos.first() {
                    Some(value) => {
                        let dir = self.abs(std::path::Path::new(&value.to_s()));
                        std::fs::create_dir_all(&dir)
                            .map_err(|e| io(format!("create {}", dir.display()), e))?;
                        dir
                    }
                    None if args.block.is_some() => {
                        // brew stages each time into a fresh directory.
                        let parent = staged.dir.parent().unwrap_or(&staged.dir).to_path_buf();
                        let mut n = 0;
                        loop {
                            let dir = parent.join(format!("{name}--stage{n}"));
                            if std::fs::create_dir(&dir).is_ok() {
                                break dir;
                            }
                            n += 1;
                            if n > 10_000 {
                                return Err(invalid(
                                    line,
                                    format!(
                                        "could not create a staging directory in {}",
                                        parent.display()
                                    ),
                                ));
                            }
                        }
                    }
                    None => {
                        return Err(invalid(line, "`stage` needs a target directory or a block"));
                    }
                };
                let entries = std::fs::read_dir(&staged.dir)
                    .map_err(|e| io(format!("read {}", staged.dir.display()), e))?;
                for entry in entries.flatten() {
                    crate::fsops::copy_recursive(&entry.path(), &target.join(entry.file_name()))
                        .map_err(|e| {
                            io(
                                format!(
                                    "stage {} into {}",
                                    entry.path().display(),
                                    target.display()
                                ),
                                e,
                            )
                        })?;
                }
                match args.block {
                    Some(block) => self
                        .fileutils(
                            "cd",
                            Args {
                                pos: vec![Value::path(target)],
                                block: Some(block),
                                ..Args::default()
                            },
                            line,
                        )
                        .expect("cd"),
                    None => Ok(Value::path(target)),
                }
            }
            _ => Err(unsupported(
                line,
                &format!("`resource.{method}`"),
                "stage, name, url, version, cached_download, fetch",
            )),
        }
    }

    /// Names of the formula's dependencies that are not build- or test-only.
    fn runtime_dep_names(&mut self) -> Vec<String> {
        self.fstate()
            .deps
            .iter()
            .filter(|(spec, _)| *spec != Spec::Head)
            .filter_map(|(_, dep)| match dep {
                Json::String(name) => Some(name.clone()),
                Json::Object(map) => map.iter().next().and_then(|(name, tags)| {
                    let tags: Vec<&str> = match tags {
                        Json::Array(list) => list.iter().filter_map(Json::as_str).collect(),
                        Json::String(tag) => vec![tag.as_str()],
                        _ => Vec::new(),
                    };
                    (!tags.iter().any(|tag| matches!(*tag, "build" | "test"))).then(|| name.clone())
                }),
                _ => None,
            })
            .filter(|name| !name.starts_with(':'))
            .map(|name| name.rsplit('/').next().unwrap_or(&name).to_owned())
            .collect()
    }

    /// brew's `virtualenv_create` and `Virtualenv#create`.
    fn virtualenv_create(
        &mut self,
        root: PathBuf,
        python: String,
        system_site: bool,
        without_pip: bool,
        line: usize,
    ) -> R<'a> {
        let root = self.abs(&root);
        let io = |what: String, error: std::io::Error| {
            crate::interp::fail(ErrorKind::Io, line, format!("{what}: {error}"))
        };
        if !root.join("bin/python").exists() {
            let mut command = vec![
                Value::str(python.as_str()),
                Value::str("-m"),
                Value::str("venv"),
            ];
            if system_site {
                command.push(Value::str("--system-site-packages"));
            }
            if without_pip {
                command.push(Value::str("--without-pip"));
            }
            command.push(Value::path(root.clone()));
            let (_, ok) = self.run_command(&command, &[], false, line)?;
            if !ok {
                return Err(crate::interp::fail(
                    ErrorKind::Command,
                    line,
                    format!("`{python} -m venv {}` failed", root.display()),
                ));
            }
            // Links and paths into a Cellar keg of python become opt paths.
            // Python reports resolved paths (`/private/tmp/...` for `/tmp/...`).
            let cellar = std::fs::canonicalize(&self.cellar)
                .unwrap_or_else(|_| self.cellar.clone())
                .to_string_lossy()
                .into_owned();
            let plain_cellar = self.cellar.to_string_lossy().into_owned();
            let opt = self.prefix.join("opt").to_string_lossy().into_owned();
            let to_opt = |text: &str| -> String {
                let Some(rest) = text
                    .strip_prefix(&format!("{cellar}/"))
                    .or_else(|| text.strip_prefix(&format!("{plain_cellar}/")))
                else {
                    return text.to_owned();
                };
                let mut parts = rest.splitn(3, '/');
                match (parts.next(), parts.next(), parts.next()) {
                    (Some(formula), Some(_), tail)
                        if formula == "python" || formula.starts_with("python@") =>
                    {
                        match tail {
                            Some(tail) => format!("{opt}/{formula}/{tail}"),
                            None => format!("{opt}/{formula}"),
                        }
                    }
                    _ => text.to_owned(),
                }
            };
            let mut stack = vec![root.clone()];
            while let Some(dir) = stack.pop() {
                for entry in std::fs::read_dir(&dir)
                    .map_err(|e| io(format!("read {}", dir.display()), e))?
                    .flatten()
                {
                    let path = entry.path();
                    let Ok(kind) = entry.file_type() else {
                        continue;
                    };
                    if kind.is_symlink() {
                        let Ok(real) = std::fs::canonicalize(&path) else {
                            continue;
                        };
                        let real = real.to_string_lossy().into_owned();
                        let target = to_opt(&real);
                        if target != real {
                            std::fs::remove_file(&path)
                                .map_err(|e| io(format!("replace {}", path.display()), e))?;
                            std::os::unix::fs::symlink(&target, &path)
                                .map_err(|e| io(format!("link {}", path.display()), e))?;
                        }
                    } else if kind.is_dir() {
                        stack.push(path);
                    } else if path.file_name().is_some_and(|n| n == "orig-prefix.txt")
                        && let Ok(text) = std::fs::read_to_string(&path)
                    {
                        let fixed = to_opt(&text);
                        if fixed != text {
                            std::fs::write(&path, fixed)
                                .map_err(|e| io(format!("write {}", path.display()), e))?;
                        }
                    }
                }
            }
            let lib64 = root.join("lib64");
            if std::fs::symlink_metadata(&lib64).is_err() {
                std::os::unix::fs::symlink("lib", &lib64)
                    .map_err(|e| io(format!("link {}", lib64.display()), e))?;
            }
            // brew: the first `= <Cellar>/python@x/<version>[/Frameworks/...]/bin`
            // in pyvenv.cfg becomes `<opt>/python@x/bin`.
            let cfg = root.join("pyvenv.cfg");
            if let Ok(text) = std::fs::read_to_string(&cfg) {
                let pattern = format!(
                    r"= *((?:{}|{})/(python@[\d.]+)/[^/\s]+(?:/Frameworks/Python\.framework/Versions/[\d.]+)?/bin)",
                    regex::escape(&cellar),
                    regex::escape(&plain_cellar)
                );
                if let Ok(re) = regex::Regex::new(&pattern)
                    && let Some(found) = re.captures(&text)
                {
                    let fixed = text.replacen(&found[1], &format!("{opt}/{}/bin", &found[2]), 1);
                    std::fs::write(&cfg, fixed)
                        .map_err(|e| io(format!("write {}", cfg.display()), e))?;
                }
            }
            if let Ok(entries) = std::fs::read_dir(root.join("bin")) {
                for entry in entries.flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name.starts_with("activate") || name.starts_with("Activate") {
                        let _ = std::fs::remove_file(entry.path());
                    }
                }
            }
        }
        // `homebrew_deps.pth`: site-packages of runtime dependencies.
        let (version, _) = self.run_command(
            &[
                Value::str(python.as_str()),
                Value::str("-c"),
                Value::str(
                    "import sys; print(f'{sys.version_info.major}.{sys.version_info.minor}')",
                ),
            ],
            &[],
            true,
            line,
        )?;
        let site = format!("lib/python{}/site-packages", version.trim());
        let mut pth = String::new();
        for dep in self.runtime_dep_names() {
            if dep == "python"
                || dep == "python3"
                || dep.starts_with("python@")
                || dep.starts_with("pypy")
            {
                continue;
            }
            let dir = self.prefix.join("opt").join(&dep).join(&site);
            if dir.exists() {
                pth.push_str(&format!(
                    "import site; site.addsitedir('{}')\n",
                    dir.display()
                ));
            }
        }
        if !pth.is_empty() {
            let site_dir = root.join(&site);
            std::fs::create_dir_all(&site_dir)
                .map_err(|e| io(format!("create {}", site_dir.display()), e))?;
            std::fs::write(site_dir.join("homebrew_deps.pth"), pth)
                .map_err(|e| io("write homebrew_deps.pth".into(), e))?;
        }
        Ok(Value::Venv(std::rc::Rc::new((root, python))))
    }

    /// Methods of a virtualenv: `pip_install`, `pip_install_and_link`,
    /// `root`, `site_packages`.
    pub(crate) fn venv_method(
        &mut self,
        root: &std::path::Path,
        python: &str,
        method: &str,
        args: Args<'a>,
        line: usize,
    ) -> R<'a> {
        let build_isolation = args.kw("build_isolation").is_none_or(|v| v.truthy());
        let targets: Vec<Value<'a>> = match args.pos.first() {
            Some(Value::Array(items)) => items.borrow().clone(),
            Some(Value::Str(text)) if text.contains('\n') => text
                .lines()
                .map(|l| Value::str(l.trim()))
                .filter(|v| !v.to_s().is_empty())
                .collect(),
            Some(value) => vec![value.clone()],
            None => Vec::new(),
        };
        let pip = |me: &mut Self, target: Vec<Value<'a>>| -> Result<(), Flow<'a>> {
            let mut command = vec![
                Value::str(python),
                Value::str("-m"),
                Value::str("pip"),
                Value::str(format!("--python={}/bin/python", root.display()).as_str()),
                Value::str("install"),
            ];
            let pip_args = Args {
                kw: Some(Value::hash(vec![
                    (Value::Sym("prefix".into()), Value::Bool(false)),
                    (
                        Value::Sym("build_isolation".into()),
                        Value::Bool(build_isolation),
                    ),
                ])),
                ..Args::default()
            };
            if let Value::Array(items) = me.std_args("std_pip_args", &pip_args, line)? {
                command.extend(items.borrow().iter().cloned());
            }
            command.extend(target);
            let shown: Vec<String> = command.iter().map(Value::to_s).collect();
            let (_, ok) = me.run_command(&command, &[], false, line)?;
            if !ok {
                return Err(crate::interp::fail(
                    ErrorKind::Command,
                    line,
                    format!("`{}` failed", shown.join(" ")),
                ));
            }
            Ok(())
        };
        let install = |me: &mut Self, targets: &[Value<'a>]| -> Result<(), Flow<'a>> {
            for target in targets {
                match target {
                    Value::Resource(name) => {
                        let staged = me
                            .install
                            .and_then(|ctx| ctx.resources.iter().find(|r| r.spec.name == **name))
                            .cloned()
                            .ok_or_else(|| {
                                invalid(line, format!("the resource {name:?} was not downloaded"))
                            })?;
                        // Stage into a fresh directory and install from it.
                        let parent = staged.dir.parent().unwrap_or(&staged.dir).to_path_buf();
                        let stage = parent.join(format!("{name}--pip"));
                        let _ = std::fs::remove_dir_all(&stage);
                        me.resource_method(
                            name,
                            "stage",
                            Args {
                                pos: vec![Value::path(stage.clone())],
                                ..Args::default()
                            },
                            line,
                        )?;
                        let wheel = staged
                            .spec
                            .url
                            .split(['?', '#'])
                            .next()
                            .unwrap_or("")
                            .rsplit('/')
                            .next()
                            .unwrap_or("")
                            .to_owned();
                        let is_wheel = wheel.ends_with("-none-any.whl")
                            && (wheel.contains("-py3") || wheel.contains(".py3"));
                        let target = if is_wheel { stage.join(&wheel) } else { stage };
                        let saved = std::mem::replace(&mut me.cwd, target.clone());
                        let r = pip(me, vec![Value::path(target)]);
                        me.cwd = saved;
                        r?;
                    }
                    other => pip(
                        me,
                        vec![Value::path(me.abs(std::path::Path::new(&other.to_s())))],
                    )?,
                }
            }
            Ok(())
        };
        match method {
            "root" => Ok(Value::path(root.to_path_buf())),
            "pip_install" => {
                install(self, &targets)?;
                Ok(Value::Nil)
            }
            "pip_install_and_link" => {
                let list = |dir: &std::path::Path| -> Vec<PathBuf> {
                    std::fs::read_dir(dir)
                        .map(|it| it.flatten().map(|e| e.path()).collect())
                        .unwrap_or_default()
                };
                let man_pages = |root: &std::path::Path| -> Vec<PathBuf> {
                    list(&root.join("share/man"))
                        .into_iter()
                        .filter(|d| {
                            d.file_name()
                                .is_some_and(|n| n.to_string_lossy().starts_with("man"))
                        })
                        .flat_map(|d| list(&d))
                        .collect()
                };
                let link_manpages = args.kw("link_manpages").is_none_or(|v| v.truthy());
                let bin_before = list(&root.join("bin"));
                let man_before = man_pages(root);
                install(self, &targets)?;
                let bin = self.formula_path("bin").expect("bin");
                let io = |what: String, error: std::io::Error| {
                    crate::interp::fail(ErrorKind::Io, line, format!("{what}: {error}"))
                };
                let mut links: Vec<(PathBuf, PathBuf)> = list(&root.join("bin"))
                    .into_iter()
                    .filter(|p| !bin_before.contains(p))
                    .map(|p| (bin.clone(), p))
                    .collect();
                if link_manpages {
                    let man = self.formula_path("man").expect("man");
                    links.extend(
                        man_pages(root)
                            .into_iter()
                            .filter(|p| !man_before.contains(p))
                            .map(|p| {
                                (
                                    man.join(
                                        p.parent().and_then(|d| d.file_name()).unwrap_or_default(),
                                    ),
                                    p,
                                )
                            }),
                    );
                }
                links.sort();
                for (dir, target) in links {
                    std::fs::create_dir_all(&dir)
                        .map_err(|e| io(format!("create {}", dir.display()), e))?;
                    let link = dir.join(target.file_name().unwrap_or_default());
                    let real_dir = std::fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
                    let real_target = target
                        .parent()
                        .and_then(|parent| std::fs::canonicalize(parent).ok())
                        .map_or_else(
                            || target.clone(),
                            |parent| parent.join(target.file_name().unwrap_or_default()),
                        );
                    let relative = crate::fsops::relative_path(&real_target, &real_dir);
                    let _ = std::fs::remove_file(&link);
                    std::os::unix::fs::symlink(&relative, &link)
                        .map_err(|e| io(format!("link {}", link.display()), e))?;
                }
                Ok(Value::Nil)
            }
            "site_packages" => {
                let (version, _) = self.run_command(
                    &[Value::str(python), Value::str("-c"), Value::str("import sys; print(f'{sys.version_info.major}.{sys.version_info.minor}')")],
                    &[],
                    true,
                    line,
                )?;
                Ok(Value::path(root.join(format!(
                    "lib/python{}/site-packages",
                    version.trim()
                ))))
            }
            _ => Err(unsupported(
                line,
                &format!("`Virtualenv#{method}`"),
                "pip_install, pip_install_and_link, root, site_packages",
            )),
        }
    }

    /// `make -j` jobs as `ENV.make_jobs` reads them from `MAKEFLAGS`.
    fn make_jobs(&self) -> usize {
        self.env_get("MAKEFLAGS")
            .and_then(|flags| {
                let at = flags.find('j')?;
                let digits: String = flags[at + 1..]
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect();
                digits.parse().ok()
            })
            .unwrap_or(1)
            .max(1)
    }

    /// brew's `std_*_args` helpers (`Formula#std_configure_args`, ...), with
    /// the same arguments in the same order.
    fn std_args(&mut self, name: &str, args: &Args<'a>, line: usize) -> R<'a> {
        let path = |me: &Self, key: &str| {
            me.formula_path(key)
                .expect("formula path")
                .to_string_lossy()
                .into_owned()
        };
        let kw_text = |key: &str| {
            args.kw(key)
                .filter(|v| !matches!(v, Value::Nil))
                .map(|v| v.to_s())
        };
        let list = |key: &str| -> Option<Vec<String>> {
            args.kw(key)
                .filter(|v| !matches!(v, Value::Nil))
                .map(|v| match v {
                    Value::Array(items) => items.borrow().iter().map(Value::to_s).collect(),
                    other => vec![other.to_s()],
                })
        };
        let words: Vec<String> = match name {
            "std_configure_args" => {
                let prefix = kw_text("prefix").unwrap_or_else(|| path(self, "prefix"));
                let libdir = kw_text("libdir").unwrap_or_else(|| "lib".into());
                let libdir = if libdir.starts_with('/') {
                    libdir
                } else {
                    format!("{prefix}/{libdir}")
                };
                vec![
                    "--disable-debug".into(),
                    "--disable-dependency-tracking".into(),
                    format!("--prefix={prefix}"),
                    format!("--libdir={libdir}"),
                ]
            }
            "std_cmake_args" => {
                let prefix = kw_text("install_prefix").unwrap_or_else(|| path(self, "prefix"));
                let libdir = kw_text("install_libdir").unwrap_or_else(|| "lib".into());
                let framework = kw_text("find_framework").unwrap_or_else(|| "LAST".into());
                let trap = self
                    .prefix
                    .join("var/ferment/cmake/trap_fetchcontent_provider.cmake");
                vec![
                    format!("-DCMAKE_INSTALL_PREFIX={prefix}"),
                    format!("-DCMAKE_INSTALL_LIBDIR={libdir}"),
                    "-DCMAKE_BUILD_TYPE=Release".into(),
                    format!("-DCMAKE_FIND_FRAMEWORK={framework}"),
                    "-DCMAKE_VERBOSE_MAKEFILE=ON".into(),
                    format!("-DCMAKE_PROJECT_TOP_LEVEL_INCLUDES={}", trap.display()),
                    "-Wno-author".into(),
                    "-DBUILD_TESTING=OFF".into(),
                    "-DCCACHE_FOUND=OFF".into(),
                ]
            }
            "std_cargo_args" => {
                let root = kw_text("root").unwrap_or_else(|| path(self, "prefix"));
                let source = kw_text("path").unwrap_or_else(|| ".".into());
                let mut out = vec![
                    "--jobs".into(),
                    self.make_jobs().to_string(),
                    "--locked".into(),
                    format!("--root={root}"),
                    format!("--path={source}"),
                ];
                if let Some(features) = list("features") {
                    out.push(format!("--features={}", features.join(",")));
                }
                if self.methods.contains_key("fetch") {
                    out.push("--offline".into());
                }
                out
            }
            "std_go_args" => {
                let output = kw_text("output")
                    .unwrap_or_else(|| format!("{}/{}", path(self, "bin"), self.name));
                let mut ldflags: Option<Vec<String>> = match args.kw("ldflags") {
                    Some(Value::Sym(s)) if &*s == "goreleaser" => {
                        let version = self.current_version();
                        let built_by = "Homebrew".to_string();
                        let date = jiffless_iso8601_now();
                        Some(vec![
                            "-X".into(),
                            format!("'main.version={version}'"),
                            "-X".into(),
                            format!("'main.commit={built_by}'"),
                            "-X".into(),
                            format!("'main.date={date}'"),
                            "-X".into(),
                            format!("'main.builtBy={built_by}'"),
                        ])
                    }
                    Some(Value::Sym(other)) => {
                        return Err(invalid(
                            line,
                            format!(
                                "Invalid ldflags: :{other}. Use a string, an array or :goreleaser"
                            ),
                        ));
                    }
                    _ => list("ldflags"),
                };
                let debug = self
                    .env_get("HOMEBREW_CCCFG")
                    .is_some_and(|cfg| cfg.contains('D'));
                if !debug {
                    let mut flags = vec!["-s".to_string(), "-w".to_string()];
                    flags.extend(ldflags.take().unwrap_or_default());
                    ldflags = Some(flags);
                }
                let mut out = vec!["-trimpath".into(), format!("-o={output}")];
                if let Some(tags) = list("tags") {
                    out.push(format!("-tags={}", tags.join(",")));
                }
                if let Some(flags) = ldflags {
                    out.push(format!("-ldflags={}", flags.join(" ")));
                }
                if let Some(flags) = list("gcflags") {
                    out.push(format!("-gcflags={}", flags.join(" ")));
                }
                out
            }
            "std_meson_args" => {
                let prefix = kw_text("prefix").unwrap_or_else(|| path(self, "prefix"));
                let libdir = kw_text("libdir").unwrap_or_else(|| "lib".into());
                vec![
                    format!("--prefix={prefix}"),
                    format!("--libdir={libdir}"),
                    "--buildtype=release".into(),
                    "--wrap-mode=nofallback".into(),
                ]
            }
            "std_pip_args" => {
                let mut out: Vec<String> = [
                    "--verbose",
                    "--no-deps",
                    "--no-binary=:all:",
                    "--ignore-installed",
                    "--no-compile",
                ]
                .map(str::to_owned)
                .to_vec();
                out.push("--uploaded-prior-to=P1D".into());
                let prefix = match args.kw("prefix") {
                    Some(Value::Nil) | Some(Value::Bool(false)) => None,
                    Some(value) => Some(value.to_s()),
                    None => Some(path(self, "prefix")),
                };
                if let Some(prefix) = prefix {
                    out.push(format!("--prefix={prefix}"));
                }
                if !args.kw("build_isolation").is_some_and(|v| v.truthy()) {
                    out.push("--no-build-isolation".into());
                }
                out
            }
            "std_cabal_v2_args" => {
                let mut out = vec![
                    format!("--jobs={}", self.make_jobs()),
                    "--max-backjumps=100000".into(),
                ];
                let installdir = match args.kw("installdir") {
                    Some(Value::Nil) => None,
                    Some(value) => Some(value.to_s()),
                    None => Some(path(self, "bin")),
                };
                if let Some(dir) = installdir {
                    out.extend([
                        "--install-method=copy".into(),
                        format!("--installdir={dir}"),
                    ]);
                }
                out
            }
            "std_npm_args" => {
                // brew's Language::Node.std_npm_install_args / local_npm_install_args.
                let ignore_scripts = args.kw("ignore_scripts").is_none_or(|v| v.truthy());
                let prefix = match args.kw("prefix") {
                    Some(Value::Nil) | Some(Value::Bool(false)) => None,
                    Some(value) => Some(value.to_s()),
                    None => Some(path(self, "libexec")),
                };
                let node_bin = self.prefix.join("opt/node/libexec/bin");
                if node_bin.is_dir() {
                    let current = self.env_get("PATH").unwrap_or_default();
                    let node_bin = node_bin.to_string_lossy().into_owned();
                    if !current.split(':').any(|dir| dir == node_bin) {
                        self.env_set("PATH".into(), format!("{node_bin}:{current}"));
                    }
                }
                let cache = self.env_get("HOMEBREW_CACHE").unwrap_or_default();
                let mut security = vec![
                    "--min-release-age=1".to_string(),
                    format!("--cache={cache}/npm_cache"),
                ];
                if ignore_scripts {
                    security.push("--ignore-scripts".into());
                }
                match prefix {
                    None => {
                        let mut out =
                            vec!["--loglevel=silly".to_string(), "--build-from-source".into()];
                        out.extend(security);
                        out
                    }
                    Some(prefix) => {
                        // Pack the package first, without its prepare/prepack/postpack scripts.
                        let manifest = self.cwd.join("package.json");
                        if let Ok(text) = std::fs::read_to_string(&manifest) {
                            let mut json: serde_json::Value = serde_json::from_str(&text).map_err(|error| {
                                invalid(line, format!("package.json in {} does not parse ({error}); fix the source or the formula", self.cwd.display()))
                            })?;
                            let removed = json
                                .get_mut("scripts")
                                .and_then(serde_json::Value::as_object_mut)
                                .map(|scripts| {
                                    ["prepare", "prepack", "postpack"]
                                        .iter()
                                        .filter(|key| scripts.remove(**key).is_some())
                                        .count()
                                })
                                .unwrap_or(0);
                            if removed > 0 {
                                let pretty = serde_json::to_string_pretty(&json).unwrap_or(text);
                                std::fs::write(&manifest, pretty).map_err(|error| {
                                    invalid(
                                        line,
                                        format!(
                                            "could not rewrite {}: {error}",
                                            manifest.display()
                                        ),
                                    )
                                })?;
                            }
                        }
                        let (output, ok) = self.run_command(
                            &[
                                Value::str("npm"),
                                Value::str("pack"),
                                Value::str("--ignore-scripts"),
                            ],
                            &[],
                            true,
                            line,
                        )?;
                        let pack = output
                            .lines()
                            .last()
                            .map(str::trim)
                            .unwrap_or("")
                            .to_owned();
                        if !ok || pack.is_empty() {
                            return Err(crate::interp::fail(
                                ErrorKind::Command,
                                line,
                                format!("npm failed to pack {}", self.cwd.display()),
                            ));
                        }
                        let _ = std::fs::create_dir_all(PathBuf::from(&prefix).join("lib"));
                        let mut out = vec![
                            "--loglevel=silly".to_string(),
                            "--global".into(),
                            "--build-from-source".into(),
                        ];
                        out.extend(security);
                        out.push(format!("--prefix={prefix}"));
                        out.push(format!("{}/{pack}", self.cwd.display()));
                        out
                    }
                }
            }
            "std_zig_args" => {
                let prefix = kw_text("prefix").unwrap_or_else(|| path(self, "prefix"));
                let mode = kw_text("release_mode").unwrap_or_else(|| "fast".into());
                if !["safe", "fast", "small"].contains(&mode.as_str()) {
                    return Err(invalid(
                        line,
                        format!("Invalid Zig release mode: {mode}. Use :safe, :fast or :small"),
                    ));
                }
                let capitalized = format!("{}{}", mode[..1].to_uppercase(), &mode[1..]);
                let cpu = kw_text("cpu").unwrap_or_else(|| "native".into());
                vec![
                    "--prefix".into(),
                    prefix,
                    format!("--release={mode}"),
                    format!("-Doptimize=Release{capitalized}"),
                    "--summary".into(),
                    "all".into(),
                    format!("-Dcpu={cpu}"),
                ]
            }
            _ => {
                return Err(unsupported(
                    line,
                    &format!("`{name}`"),
                    "std_configure_args, std_cmake_args, std_cargo_args, std_go_args, std_meson_args, std_npm_args, std_pip_args, std_cabal_v2_args, std_zig_args",
                ));
            }
        };
        Ok(Value::array(words.into_iter().map(Value::str).collect()))
    }

    fn service_fn(&mut self, name: &str, args: &Args<'a>, line: usize) -> Option<R<'a>> {
        let arg0 = args.pos.first().cloned();
        let value: Json = match name {
            "run" => {
                let Collector::Service(s) = &mut self.collector else {
                    unreachable!()
                };
                match arg0 {
                    Some(v) => {
                        s.run = Some(match &v {
                            Value::Array(a) => Json::Array(
                                a.borrow()
                                    .iter()
                                    .map(|x| json!(escape_api_string(&x.to_s())))
                                    .collect(),
                            ),
                            other => json!(escape_api_string(&other.to_s())),
                        });
                    }
                    None => {
                        let mut m = Map::new();
                        for (k, v) in args.kw_pairs() {
                            let cmd = match &v {
                                Value::Array(a) => Json::Array(
                                    a.borrow().iter().map(|x| json!(x.to_s())).collect(),
                                ),
                                other => json!(other.to_s()),
                            };
                            m.insert(format!(":{}", k.to_s()), cmd);
                        }
                        s.run_kwargs = Some(Json::Object(m));
                    }
                }
                return Some(Ok(Value::Nil));
            }
            "name" if args.kw.is_some() => {
                let v = args.kw.as_ref().map(Value::to_json).unwrap_or(Json::Null);
                let Collector::Service(s) = &mut self.collector else {
                    unreachable!()
                };
                s.name = Some(v);
                return Some(Ok(Value::Nil));
            }
            "std_service_path_env" => {
                let p = self.prefix.display();
                return Some(Ok(Value::str(format!(
                    "{p}/bin:{p}/sbin:/usr/bin:/bin:/usr/sbin:/sbin"
                ))));
            }
            "keep_alive" => match arg0 {
                Some(Value::Bool(b)) => json!({":always": b}),
                _ => match &args.kw {
                    Some(kw) => kw.to_json(),
                    None => {
                        return Some(Err(invalid(
                            line,
                            "`keep_alive` needs true, false or a hash such as `successful_exit: false`",
                        )));
                    }
                },
            },
            "environment_variables" => {
                let mut m = Map::new();
                for (k, v) in args.kw_pairs().into_iter().chain(match &arg0 {
                    Some(Value::Hash(h)) => h.borrow().clone(),
                    _ => Vec::new(),
                }) {
                    m.insert(format!(":{}", k.to_s()), json!(v.to_s()));
                }
                Json::Object(m)
            }
            "working_dir" | "root_dir" | "input_path" | "log_path" | "error_log_path" | "cron" => {
                match &arg0 {
                    Some(v) => json!(escape_api_string(&v.to_s())),
                    None => return Some(Err(invalid(line, format!("`{name}` needs a path")))),
                }
            }
            "run_type"
            | "process_type"
            | "interval"
            | "launch_only_once"
            | "require_root"
            | "restart_delay"
            | "throttle_interval"
            | "stop_timeout"
            | "nice"
            | "macos_legacy_timers"
            | "sockets" => match (&arg0, &args.kw) {
                (Some(v), _) => v.to_json(),
                (None, Some(kw)) => kw.to_json(),
                (None, None) => return Some(Err(invalid(line, format!("`{name}` needs a value")))),
            },
            _ => return None,
        };
        let key = SERVICE_KEYS
            .iter()
            .find(|k| **k == name)
            .copied()
            .expect("service key");
        let Collector::Service(s) = &mut self.collector else {
            unreachable!()
        };
        s.fields.retain(|(k, _)| *k != key);
        s.fields.push((key, value));
        Some(Ok(Value::Nil))
    }

    fn bottle_fn(&mut self, name: &str, args: &Args<'a>, line: usize) -> R<'a> {
        let Collector::Bottle(b) = &mut self.collector else {
            unreachable!()
        };
        match name {
            "root_url" => b.root_url = args.pos.first().map(Value::to_s),
            "rebuild" | "revision" => {
                b.rebuild = match args.pos.first() {
                    Some(Value::Int(n)) => *n,
                    _ => return Err(invalid(line, "`rebuild` needs an integer")),
                }
            }
            "cellar" => b.cellar = args.pos.first().map(Value::to_json),
            "prefix" => {}
            "manifest_sha256" => b.manifest_sha256 = args.pos.first().map(Value::to_s),
            "sha256" => {
                let mut cellar = None;
                let mut specs = Vec::new();
                for (k, v) in args.kw_pairs() {
                    match (&k, &v) {
                        (Value::Sym(s), _) if &**s == "cellar" => cellar = Some(v.to_json()),
                        (Value::Sym(s), _) if &**s == "manifest_sha256" => {}
                        (Value::Sym(tag), Value::Str(sha)) => {
                            specs.push((tag.to_string(), sha.to_string()))
                        }
                        // Old form: `sha256 "abc" => :sonoma`.
                        (Value::Str(sha), Value::Sym(tag)) => {
                            specs.push((tag.to_string(), sha.to_string()))
                        }
                        _ => {}
                    }
                }
                b.specs
                    .extend(specs.into_iter().map(|(t, s)| (t, s, cellar.clone())));
            }
            _ => {
                return Err(unsupported(
                    line,
                    &format!("`{name}` inside `bottle do`"),
                    "root_url, rebuild, sha256",
                ));
            }
        }
        Ok(Value::Nil)
    }
}

/// The current UTC time as `YYYY-MM-DDTHH:MM:SSZ` (Ruby's `Time#iso8601`
/// for brew's `time` in a build).
fn jiffless_iso8601_now() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    // Civil from days (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60
    )
}

/// brew's `Requirement#name` for a requirement class: the class name
/// without its namespace and `Requirement`/`Dependency` suffix, downcased.
fn requirement_name(class: &str) -> String {
    let short = class.rsplit("::").next().unwrap_or(class);
    let short = short
        .strip_suffix("Requirement")
        .or_else(|| short.strip_suffix("Dependency"))
        .unwrap_or(short);
    short.to_lowercase()
}
