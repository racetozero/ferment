//! Runtime values, their Ruby string forms, equality, version ordering and
//! the JSON encoding used by Homebrew's internal API.

use std::cell::RefCell;
use std::cmp::Ordering;
use std::path::PathBuf;
use std::rc::Rc;

use serde_json::{Map, Value as Json};

use crate::ast::{Node, Param};

pub(crate) type Shared<T> = Rc<RefCell<T>>;

#[derive(Clone)]
pub(crate) enum Value<'a> {
    Nil,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Rc<str>),
    Sym(Rc<str>),
    Array(Shared<Vec<Value<'a>>>),
    /// Insertion-ordered pairs; hashes in these files are tiny, so lookup is linear.
    Hash(Shared<Vec<(Value<'a>, Value<'a>)>>),
    Path(Rc<PathBuf>),
    Version(Rc<str>),
    Regex(Rc<str>),
    Proc(Rc<Closure<'a>>),
    /// A built-in module or class such as `OS`, `Hardware::CPU` or `Dir`.
    Module(&'static str),
    /// `Formula["name"]`: another formula, known only by name.
    FormulaRef(Rc<str>),
    /// `lo..hi` or `lo...hi` (exclusive); nil ends are endless.
    Range(Rc<(Value<'a>, Value<'a>, bool)>),
    /// A class or module the formula's files define.
    Class(Rc<str>),
    /// An instance of such a class (`ConfigProvider.new(...)`).
    Object(Rc<crate::interp::Object<'a>>),
    /// `resource("name")` during install.
    Resource(Rc<str>),
    /// A successful regex match (`MatchData`).
    Match(Rc<crate::regexp::MatchInfo>),
    /// A Python virtualenv from `virtualenv_create`: root and python.
    Venv(Rc<(PathBuf, String)>),
    /// The string an `inreplace` block edits.
    Inreplace(Shared<String>),
    /// `self` in a formula, cask or Brewfile body.
    SelfObj,
}

pub(crate) struct Closure<'a> {
    pub params: &'a [Param],
    pub body: &'a [Node],
    pub scope: Shared<Scope<'a>>,
    pub line: usize,
}

#[derive(Default)]
pub(crate) struct Scope<'a> {
    pub vars: Vec<(&'a str, Value<'a>)>,
    pub parent: Option<Shared<Scope<'a>>>,
}

impl<'a> Scope<'a> {
    pub(crate) fn root() -> Shared<Scope<'a>> {
        Rc::new(RefCell::new(Scope::default()))
    }

    pub(crate) fn child(parent: &Shared<Scope<'a>>) -> Shared<Scope<'a>> {
        Rc::new(RefCell::new(Scope {
            vars: Vec::new(),
            parent: Some(parent.clone()),
        }))
    }

    pub(crate) fn get(scope: &Shared<Scope<'a>>, name: &str) -> Option<Value<'a>> {
        let s = scope.borrow();
        if let Some((_, v)) = s.vars.iter().find(|(n, _)| *n == name) {
            return Some(v.clone());
        }
        s.parent.as_ref().and_then(|p| Scope::get(p, name))
    }

    /// Assign to the nearest scope that has `name`, else define it here.
    pub(crate) fn set(scope: &Shared<Scope<'a>>, name: &'a str, value: Value<'a>) {
        if !Scope::assign_existing(scope, name, &value) {
            scope.borrow_mut().vars.push((name, value));
        }
    }

    fn assign_existing(scope: &Shared<Scope<'a>>, name: &str, value: &Value<'a>) -> bool {
        let mut s = scope.borrow_mut();
        if let Some(slot) = s.vars.iter_mut().find(|(n, _)| *n == name) {
            slot.1 = value.clone();
            return true;
        }
        match s.parent.clone() {
            Some(p) => {
                drop(s);
                Scope::assign_existing(&p, name, value)
            }
            None => false,
        }
    }

    pub(crate) fn define(scope: &Shared<Scope<'a>>, name: &'a str, value: Value<'a>) {
        scope.borrow_mut().vars.push((name, value));
    }
}

impl<'a> Value<'a> {
    pub(crate) fn str(s: impl AsRef<str>) -> Self {
        Value::Str(Rc::from(s.as_ref()))
    }

    pub(crate) fn sym(s: impl AsRef<str>) -> Self {
        Value::Sym(Rc::from(s.as_ref()))
    }

    pub(crate) fn path(p: impl Into<PathBuf>) -> Self {
        Value::Path(Rc::new(p.into()))
    }

    pub(crate) fn array(items: Vec<Value<'a>>) -> Self {
        Value::Array(Rc::new(RefCell::new(items)))
    }

    pub(crate) fn hash(pairs: Vec<(Value<'a>, Value<'a>)>) -> Self {
        Value::Hash(Rc::new(RefCell::new(pairs)))
    }

    pub(crate) fn truthy(&self) -> bool {
        !matches!(self, Value::Nil | Value::Bool(false))
    }

    pub(crate) fn type_name(&self) -> &'static str {
        match self {
            Value::Nil => "nil",
            Value::Bool(_) => "Boolean",
            Value::Int(_) => "Integer",
            Value::Float(_) => "Float",
            Value::Str(_) => "String",
            Value::Sym(_) => "Symbol",
            Value::Array(_) => "Array",
            Value::Hash(_) => "Hash",
            Value::Path(_) => "Pathname",
            Value::Version(_) => "Version",
            Value::Regex(_) => "Regexp",
            Value::Proc(_) => "Proc",
            Value::Module(m) => m,
            Value::FormulaRef(_) => "Formula",
            Value::Resource(_) => "Resource",
            Value::Class(_) => "Class",
            Value::Range(_) => "Range",
            Value::Object(_) => "Object",
            Value::Venv(_) => "Virtualenv",
            Value::Match(_) => "MatchData",
            Value::Inreplace(_) => "String",
            Value::SelfObj => "self",
        }
    }

    /// Ruby `to_s`.
    pub(crate) fn to_s(&self) -> String {
        match self {
            Value::Nil => String::new(),
            Value::Bool(b) => b.to_string(),
            Value::Int(n) => n.to_string(),
            Value::Float(f) => float_to_s(*f),
            Value::Str(s)
            | Value::Sym(s)
            | Value::Version(s)
            | Value::Regex(s)
            | Value::FormulaRef(s)
            | Value::Class(s)
            | Value::Resource(s) => s.to_string(),
            Value::Path(p) => p.to_string_lossy().into_owned(),
            Value::Venv(venv) => venv.0.to_string_lossy().into_owned(),
            Value::Match(m) => m.groups[0].clone().unwrap_or_default(),
            Value::Object(o) => format!("#<{}>", o.class),
            Value::Range(r) => format!(
                "{}{}{}",
                r.0.to_s(),
                if r.2 { "..." } else { ".." },
                r.1.to_s()
            ),
            Value::Inreplace(s) => s.borrow().clone(),
            Value::Module(m) => m.to_string(),
            Value::Array(_) | Value::Hash(_) => self.inspect(),
            Value::Proc(_) => "#<Proc>".into(),
            Value::SelfObj => "main".into(),
        }
    }

    /// Ruby `inspect`.
    pub(crate) fn inspect(&self) -> String {
        self.inspect_at(0)
    }

    /// `inspect` at nesting `depth`; like Ruby, a recursive array or hash
    /// prints as `[...]` or `{...}` instead of recursing forever.
    fn inspect_at(&self, depth: usize) -> String {
        if depth > 64 {
            match self {
                Value::Array(_) => return "[...]".into(),
                Value::Hash(_) => return "{...}".into(),
                _ => {}
            }
        }
        match self {
            Value::Nil => "nil".into(),
            Value::Str(s) => format!("{s:?}"),
            Value::Sym(s) => format!(":{s}"),
            Value::Path(p) => format!("#<Pathname:{}>", p.display()),
            Value::Version(v) => format!("#<Version {v:?}>"),
            Value::Regex(r) => format!("/{r}/"),
            Value::Array(items) => {
                let parts: Vec<String> = items
                    .borrow()
                    .iter()
                    .map(|item| item.inspect_at(depth + 1))
                    .collect();
                format!("[{}]", parts.join(", "))
            }
            Value::Hash(pairs) => {
                let parts: Vec<String> = pairs
                    .borrow()
                    .iter()
                    .map(|(k, v)| match k {
                        Value::Sym(s) => format!("{s}: {}", v.inspect_at(depth + 1)),
                        _ => format!("{} => {}", k.inspect_at(depth + 1), v.inspect_at(depth + 1)),
                    })
                    .collect();
                if parts.is_empty() {
                    "{}".into()
                } else {
                    format!("{{{}}}", parts.join(", "))
                }
            }
            other => other.to_s(),
        }
    }

    /// The text of a string-like value (`String`, `Symbol`, `Pathname`, `Version`).
    pub(crate) fn as_text(&self) -> Option<String> {
        match self {
            Value::Str(s) | Value::Sym(s) | Value::Version(s) => Some(s.to_string()),
            Value::Path(p) => Some(p.to_string_lossy().into_owned()),
            Value::Inreplace(s) => Some(s.borrow().clone()),
            _ => None,
        }
    }

    pub(crate) fn hash_get(&self, key: &Value<'a>) -> Option<Value<'a>> {
        let Value::Hash(pairs) = self else {
            return None;
        };
        pairs
            .borrow()
            .iter()
            .find(|(k, _)| k.eq_value(key))
            .map(|(_, v)| v.clone())
    }

    /// `kw[:name]` for a keyword-argument hash.
    pub(crate) fn kw(&self, name: &str) -> Option<Value<'a>> {
        let Value::Hash(pairs) = self else {
            return None;
        };
        pairs
            .borrow()
            .iter()
            .find(|(k, _)| matches!(k, Value::Sym(s) if &**s == name))
            .map(|(_, v)| v.clone())
    }

    pub(crate) fn eq_value(&self, other: &Value<'a>) -> bool {
        self.eq_at(other, 0)
    }

    /// `==` at nesting `depth`. Like Ruby's recursion guard, the same array
    /// or hash equals itself, and nesting past 64 (a recursive value) counts
    /// as equal instead of recursing forever.
    fn eq_at(&self, other: &Value<'a>, depth: usize) -> bool {
        if depth > 64 {
            return true;
        }
        match (self, other) {
            (Value::Nil, Value::Nil) => true,
            (Value::Bool(a), Value::Bool(b)) => a == b,
            (Value::Int(a), Value::Int(b)) => a == b,
            (Value::Float(a), Value::Float(b)) => a == b,
            (Value::Int(a), Value::Float(b)) | (Value::Float(b), Value::Int(a)) => {
                (*a as f64) == *b
            }
            (Value::Str(a), Value::Str(b)) => a == b,
            (Value::Sym(a), Value::Sym(b)) => a == b,
            (Value::Path(a), Value::Path(b)) => a == b,
            (Value::Version(a), Value::Version(b)) => compare_versions(a, b) == Ordering::Equal,
            (Value::Version(a), Value::Str(b)) | (Value::Str(b), Value::Version(a)) => {
                compare_versions(a, b) == Ordering::Equal
            }
            (Value::Inreplace(a), Value::Str(b)) | (Value::Str(b), Value::Inreplace(a)) => {
                *a.borrow() == **b
            }
            (Value::Regex(a), Value::Regex(b)) => a == b,
            (Value::Module(a), Value::Module(b)) => a == b,
            (Value::FormulaRef(a), Value::FormulaRef(b)) => a == b,
            (Value::Array(a), Value::Array(b)) if Rc::ptr_eq(a, b) => true,
            (Value::Hash(a), Value::Hash(b)) if Rc::ptr_eq(a, b) => true,
            (Value::Array(a), Value::Array(b)) => {
                let (a, b) = (a.borrow(), b.borrow());
                a.len() == b.len() && a.iter().zip(b.iter()).all(|(x, y)| x.eq_at(y, depth + 1))
            }
            (Value::Hash(a), Value::Hash(b)) => {
                let (a, b) = (a.borrow(), b.borrow());
                a.len() == b.len()
                    && a.iter().all(|(k, v)| {
                        b.iter()
                            .any(|(k2, v2)| k.eq_at(k2, depth + 1) && v.eq_at(v2, depth + 1))
                    })
            }
            (Value::SelfObj, Value::SelfObj) => true,
            _ => false,
        }
    }

    /// Ruby's `JSON.parse`: objects become Hashes with String keys.
    pub(crate) fn from_json(json: &Json) -> Value<'a> {
        match json {
            Json::Null => Value::Nil,
            Json::Bool(b) => Value::Bool(*b),
            Json::Number(n) => n
                .as_i64()
                .map_or_else(|| Value::Float(n.as_f64().unwrap_or(0.0)), Value::Int),
            Json::String(s) => Value::str(s),
            Json::Array(items) => Value::array(items.iter().map(Value::from_json).collect()),
            Json::Object(map) => Value::hash(
                map.iter()
                    .map(|(k, v)| (Value::str(k), Value::from_json(v)))
                    .collect(),
            ),
        }
    }

    /// Plain JSON, as Ruby's `JSON.generate` writes it.
    pub(crate) fn to_plain_json(&self) -> Json {
        match self {
            Value::Nil => Json::Null,
            Value::Bool(b) => Json::Bool(*b),
            Value::Int(n) => Json::from(*n),
            Value::Float(f) => serde_json::Number::from_f64(*f).map_or(Json::Null, Json::Number),
            Value::Array(items) => {
                Json::Array(items.borrow().iter().map(Value::to_plain_json).collect())
            }
            Value::Hash(pairs) => Json::Object(
                pairs
                    .borrow()
                    .iter()
                    .map(|(k, v)| (k.to_s(), v.to_plain_json()))
                    .collect(),
            ),
            other => Json::String(other.to_s()),
        }
    }

    /// JSON in the encoding of Homebrew's internal API: symbols become
    /// `":name"`, strings that start with `:` or `\` get a leading `\`.
    pub(crate) fn to_json(&self) -> Json {
        self.to_json_at(0)
    }

    /// `to_json` at nesting `depth`; a recursive value stops at 64 as `[...]`.
    fn to_json_at(&self, depth: usize) -> Json {
        if depth > 64 && matches!(self, Value::Array(_) | Value::Hash(_)) {
            return Json::String("[...]".into());
        }
        match self {
            Value::Nil => Json::Null,
            Value::Bool(b) => Json::Bool(*b),
            Value::Int(n) => Json::from(*n),
            Value::Float(f) => serde_json::Number::from_f64(*f).map_or(Json::Null, Json::Number),
            Value::Sym(s) => Json::String(format!(":{s}")),
            Value::Array(items) => Json::Array(
                items
                    .borrow()
                    .iter()
                    .map(|item| item.to_json_at(depth + 1))
                    .collect(),
            ),
            Value::Hash(pairs) => {
                let mut map = Map::new();
                for (k, v) in pairs.borrow().iter() {
                    let key = match k {
                        Value::Sym(s) => format!(":{s}"),
                        other => escape_api_string(&other.to_s()),
                    };
                    map.insert(key, v.to_json_at(depth + 1));
                }
                Json::Object(map)
            }
            other => Json::String(escape_api_string(&other.to_s())),
        }
    }
}

pub(crate) fn escape_api_string(s: &str) -> String {
    if s.starts_with(':') || s.starts_with('\\') {
        format!("\\{s}")
    } else {
        s.to_string()
    }
}

pub(crate) fn float_to_s(f: f64) -> String {
    if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e16 {
        format!("{f:.1}")
    } else {
        f.to_string()
    }
}

/// Remove blank values the way `deep_compact_blank` does (nil, false, "",
/// [], {} and 0), keeping `false` and `0` when `keep_falsey` is set.
pub(crate) fn compact_blank(v: Json, keep_falsey: bool) -> Option<Json> {
    match v {
        Json::Null => None,
        Json::Bool(false) if !keep_falsey => None,
        Json::Number(n) if !keep_falsey && n.as_f64() == Some(0.0) => None,
        Json::String(s) if s.is_empty() => None,
        Json::Array(items) => {
            let items: Vec<Json> = items
                .into_iter()
                .filter_map(|i| compact_blank(i, keep_falsey))
                .collect();
            if items.is_empty() {
                None
            } else {
                Some(Json::Array(items))
            }
        }
        Json::Object(map) => {
            let map: Map<String, Json> = map
                .into_iter()
                .filter_map(|(k, v)| compact_blank(v, keep_falsey).map(|v| (k, v)))
                .collect();
            if map.is_empty() {
                None
            } else {
                Some(Json::Object(map))
            }
        }
        other => Some(other),
    }
}

/// macOS release names that Homebrew's `MacOSVersion::SYMBOLS` knows.
pub(crate) const MACOS_RELEASES: &[(&str, u32, u32)] = &[
    ("golden_gate", 27, 0),
    ("tahoe", 26, 0),
    ("sequoia", 15, 0),
    ("sonoma", 14, 0),
    ("ventura", 13, 0),
    ("monterey", 12, 0),
    ("big_sur", 11, 0),
    ("catalina", 10, 15),
    ("mojave", 10, 14),
    ("high_sierra", 10, 13),
    ("sierra", 10, 12),
    ("el_capitan", 10, 11),
];

pub(crate) fn macos_release(name: &str) -> Option<(u32, u32)> {
    MACOS_RELEASES
        .iter()
        .find(|(n, _, _)| *n == name)
        .map(|(_, a, b)| (*a, *b))
}

/// Compare macOS versions the way `MacOSVersion` does: by major version for
/// 11 and later, by major and minor for 10.x.
pub(crate) fn compare_macos(a: (u32, u32), b: (u32, u32)) -> Ordering {
    if a.0 >= 11 && b.0 >= 11 {
        a.0.cmp(&b.0)
    } else {
        a.cmp(&b)
    }
}

#[derive(Debug, PartialEq)]
enum VersionToken<'s> {
    Num(u64),
    Pre(u8, &'s str),
    Post(&'s str),
    Text(&'s str),
}

fn version_tokens(v: &str) -> Vec<VersionToken<'_>> {
    let mut out = Vec::new();
    let b = v.as_bytes();
    let mut i = 0;
    while i < b.len() {
        let start = i;
        if b[i].is_ascii_digit() {
            while i < b.len() && b[i].is_ascii_digit() {
                i += 1;
            }
            out.push(VersionToken::Num(v[start..i].parse().unwrap_or(u64::MAX)));
        } else if b[i].is_ascii_alphabetic() {
            while i < b.len() && b[i].is_ascii_alphabetic() {
                i += 1;
            }
            let word = &v[start..i];
            let lower = word.to_ascii_lowercase();
            let tok = match lower.as_str() {
                "alpha" | "a" => VersionToken::Pre(0, word),
                "beta" | "b" => VersionToken::Pre(1, word),
                "pre" => VersionToken::Pre(2, word),
                "rc" => VersionToken::Pre(3, word),
                "p" | "patch" | "post" => VersionToken::Post(word),
                _ => VersionToken::Text(word),
            };
            out.push(tok);
        } else {
            i += 1;
        }
    }
    out
}

/// Version ordering modelled on Homebrew's `Version#<=>`: numbers compare
/// numerically, missing parts equal zero, pre-releases (`alpha`, `beta`, `rc`)
/// sort before the release and post-releases (`p1`) after it.
pub(crate) fn compare_versions(a: &str, b: &str) -> Ordering {
    let (ta, tb) = (version_tokens(a), version_tokens(b));
    let n = ta.len().max(tb.len());
    for i in 0..n {
        let ord = match (ta.get(i), tb.get(i)) {
            (Some(x), Some(y)) => compare_tokens(x, y),
            (Some(x), None) => compare_null(x).reverse(),
            (None, Some(y)) => compare_null(y),
            (None, None) => Ordering::Equal,
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    Ordering::Equal
}

/// Order of a missing token relative to `t`.
fn compare_null(t: &VersionToken<'_>) -> Ordering {
    match t {
        VersionToken::Num(0) => Ordering::Equal,
        VersionToken::Num(_) | VersionToken::Post(_) | VersionToken::Text(_) => Ordering::Less,
        VersionToken::Pre(..) => Ordering::Greater,
    }
}

fn compare_tokens(x: &VersionToken<'_>, y: &VersionToken<'_>) -> Ordering {
    use VersionToken::*;
    match (x, y) {
        (Num(a), Num(b)) => a.cmp(b),
        (Pre(a, sa), Pre(b, sb)) => a.cmp(b).then_with(|| sa.cmp(sb)),
        (Num(_), _) => Ordering::Greater,
        (_, Num(_)) => Ordering::Less,
        (Pre(..), _) => Ordering::Less,
        (_, Pre(..)) => Ordering::Greater,
        (Post(a) | Text(a), Post(b) | Text(b)) => a.cmp(b),
    }
}

/// One rule of Homebrew's `Version::VERSION_PARSERS` (`version.rb`): a URL
/// rule matches the whole URL, a stem rule matches the file name without
/// its extension. `underscores` turns `1_39_0` into `1.39.0`.
struct VersionRule {
    pattern: String,
    /// Compiled when a URL first tries this rule: most match an early one.
    regex: std::sync::OnceLock<regex::Regex>,
    whole_url: bool,
    underscores: bool,
}

/// Homebrew's version parsers, in order; the first match wins.
static VERSION_RULES: std::sync::LazyLock<Vec<VersionRule>> = std::sync::LazyLock::new(|| {
    const NUM_OPT: &str = r"(?:\d+(?:\.\d+)*)";
    const NUM_DOTS: &str = r"(?:\d+(?:\.\d+)+)";
    const MINOR_OR_PATCH: &str = r"(?:\d+(?:\.\d+){1,2})";
    const CONTENT: &str = r"(?:[._-](?i:bin|dist|stable|src|sources?|final|full))";
    const PRE: &str = r"(?:[._-]?(?i:alpha|beta|pre|rc)\.?\d{0,2})";
    let rules: Vec<(bool, String)> = vec![
        (false, r"(?:^|[._-]?)v?(\d{4}-\d{2}-\d{2})".into()),
        (
            true,
            r"github\.com/.+/(?:zip|tar)ball/(?:v|\w+-)?((?:\d+[._-])+\d*)$".into(),
        ),
        (
            true,
            format!(r"github\.com/.+/releases/download/(?:[rvV]_?)?({NUM_DOTS})/"),
        ),
        (true, r"[_-]([Rr]\d+[AaBb]\d*(?:-\d+)?)".into()),
        (false, r"((?:\d+_)+\d+)$".into()),
        (
            false,
            format!(r"[_-]({NUM_DOTS}-(?:p|P|rc|RC)?\d+){CONTENT}?$"),
        ),
        (false, format!(r"^v?({NUM_DOTS}(?:-{NUM_OPT})+)")),
        (true, format!(r"[-v]({NUM_OPT})$")),
        (false, r"-(\d+-\d+)".into()),
        (false, format!(r"-({NUM_OPT})$")),
        (false, format!(r"-({NUM_OPT}(?:.post\d+)?)$")),
        (false, format!(r"-({NUM_OPT}(?:[abc]|rc|RC)\d*)$")),
        (false, format!(r"-({NUM_OPT}-(?:alpha|beta|rc)\d*)$")),
        (false, format!(r"-({MINOR_OR_PATCH})-w(?:in)?(?:32|64)$")),
        (false, format!(r"\.({MINOR_OR_PATCH})\+opam$")),
        (
            false,
            format!(r"[_-]({MINOR_OR_PATCH}(?:-\d+)?)[._-](?:i[36]86|x86|x64(?:[_-](?:32|64))?)$"),
        ),
        (false, format!(r"[-.vV]?({NUM_DOTS}{PRE})")),
        (false, format!(r"({NUM_OPT})$")),
        (false, format!(r"[-vV]({NUM_DOTS}[abc]?){CONTENT}$")),
        (false, format!(r"-({NUM_DOTS})-")),
        (false, format!(r"_({NUM_OPT}[abc]?)\.orig$")),
        (false, r"-v?(\d[^-]+)".into()),
        (false, r"_v?(\d[^_]+)".into()),
        (true, r"/(?:[rvV]_?)?(\d+\.\d+(?:\.\d+){0,2})".into()),
        (false, r"\.v(\d+[a-z]?)".into()),
        (true, format!(r"[-.vV]?({NUM_DOTS}{PRE}?)")),
    ];
    rules
        .into_iter()
        .enumerate()
        .map(|(i, (whole_url, pattern))| VersionRule {
            pattern,
            regex: std::sync::OnceLock::new(),
            whole_url,
            underscores: i == 4,
        })
        .collect()
});

/// Homebrew's `Pathname#extname`: compound archive extensions count as one,
/// and a trailing version number is not an extension.
fn brew_extname(basename: &str) -> &str {
    static ARCHIVE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"(\.(?:tar|cpio|pax)\.(?:gz|bz2|lz|xz|zst|Z))$").expect("valid")
    });
    static VERSION_TAIL: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\b\d+\.\d+[^.]*$").expect("valid"));
    if let Some(m) = ARCHIVE.captures(basename).and_then(|c| c.get(1)) {
        return &basename[m.start()..];
    }
    if VERSION_TAIL.is_match(basename) && !basename.ends_with(".7z") {
        return "";
    }
    // Ruby's `File.extname`: the last `.ext`, not for dot files.
    match basename.rfind('.') {
        Some(0) | None => "",
        Some(i) if i + 1 == basename.len() => "",
        Some(i) => &basename[i..],
    }
}

/// The version Homebrew's `Version.detect` finds in a download URL, with the
/// same ordered rules (`Library/Homebrew/version.rb`).
pub(crate) fn version_from_url(url: &str) -> Option<String> {
    // Homebrew's rough decode (`URI.decode_www_form_component`).
    let raw = url.as_bytes();
    let mut bytes = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let hex = raw
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (raw[i], hex) {
            (b'+', _) => bytes.push(b' '),
            (b'%', Some(b)) => {
                bytes.push(b);
                i += 2;
            }
            (b, _) => bytes.push(b),
        }
        i += 1;
    }
    let spec = String::from_utf8_lossy(&bytes).into_owned();
    let spec = spec.trim_end_matches('/');
    let basename = spec.rsplit('/').next().unwrap_or(spec);
    // `StemParser.process_spec`.
    let stem = if (spec.contains("sourceforge.net/") || spec.contains("sf.net/"))
        && spec.ends_with("/download")
    {
        // `.../project/file.tar.gz/download`: the stem of the directory.
        let dir = spec.rsplit_once('/').map_or("", |(dir, _)| dir);
        let base = dir.rsplit('/').next().unwrap_or(dir);
        base.strip_suffix(brew_extname(base)).unwrap_or(base)
    } else if spec.rfind('.').is_some_and(|i| {
        i + 1 < spec.len() && !spec[i + 1..].bytes().any(|b| b.is_ascii_alphabetic())
    }) {
        // `NO_FILE_EXTENSION_REGEX`: a numeric tail is kept whole.
        basename
    } else {
        basename
            .strip_suffix(brew_extname(basename))
            .unwrap_or(basename)
    };
    VERSION_RULES.iter().find_map(|rule| {
        let text = if rule.whole_url { spec } else { stem };
        let regex = rule
            .regex
            .get_or_init(|| regex::Regex::new(&rule.pattern).expect("valid version rule"));
        let found = regex.captures(text)?.get(1)?.as_str();
        if found.is_empty() {
            return None;
        }
        Some(if rule.underscores {
            found.replace('_', ".")
        } else {
            found.to_owned()
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_ordering() {
        assert_eq!(compare_versions("0.6.0", "0.13.0"), Ordering::Less);
        assert_eq!(compare_versions("1.0", "1.0.0"), Ordering::Equal);
        assert_eq!(compare_versions("1.0rc1", "1.0"), Ordering::Less);
        assert_eq!(compare_versions("1.0", "1.0p1"), Ordering::Less);
        assert_eq!(compare_versions("2.10", "2.9"), Ordering::Greater);
    }

    /// Compares with a `url<TAB>version` file written by brew's own
    /// `Version.detect` (see ExecPlan fm-0011).
    #[test]
    #[ignore = "needs FERMENT_VERSION_ORACLE"]
    fn url_versions_match_brew_oracle() {
        let Some(path) = std::env::var_os("FERMENT_VERSION_ORACLE") else {
            return;
        };
        let text = std::fs::read_to_string(path).expect("read oracle");
        let mut wrong = Vec::new();
        let mut total = 0;
        for line in text.lines() {
            let Some((url, want)) = line.split_once('\t') else {
                continue;
            };
            total += 1;
            let got = version_from_url(url).unwrap_or_default();
            if got != want {
                wrong.push(format!("{url}: brew {want:?}, ferment {got:?}"));
            }
        }
        for w in wrong.iter().take(40) {
            eprintln!("{w}");
        }
        assert!(wrong.is_empty(), "{} of {total} differ", wrong.len());
    }

    #[test]
    fn url_versions_follow_brew_rules() {
        for (url, want) in [
            (
                "https://github.com/miklosn/cmdperf/archive/refs/tags/v0.2.0.tar.gz",
                "0.2.0",
            ),
            ("https://github.com/foo/bar/tarball/v1.2.3", "1.2.3"),
            ("https://github.com/petdance/ack/tarball/1.93_02", "1.93_02"),
            (
                "https://downloads.sf.net/boost/boost_1_39_0.tar.bz2",
                "1.39.0",
            ),
            ("https://x.org/ruby-1.9.1-p243.tar.gz", "1.9.1-p243"),
            ("https://waf.io/waf-1.8.12", "1.8.12"),
            (
                "https://codeload.github.com/gsamokovarov/jump/tar.gz/v0.7.1",
                "0.7.1",
            ),
            ("https://x.org/foobar-4.5.0-beta1.tar.gz", "4.5.0-beta1"),
            (
                "https://www.openssl.org/source/openssl-0.9.8s.tar.gz",
                "0.9.8s",
            ),
            ("https://x.org/astyle_1.23_macosx.tar.gz", "1.23"),
            (
                "http://mirrors.jenkins-ci.org/war/1.486/jenkins.war",
                "1.486",
            ),
            ("https://www.ijg.org/files/jpegsrc.v8d.tar.gz", "8d"),
            (
                "https://secure.php.net/get/php-7.1.10.tar.bz2/from/this/mirror",
                "7.1.10",
            ),
            ("https://x.org/2023-09-28.tar.gz", "2023-09-28"),
            (
                "https://github.com/dlang/dmd/archive/v2.074.0-rc1.tar.gz",
                "2.074.0-rc1",
            ),
            ("https://x.org/dash_0.5.5.1.orig.tar.gz", "0.5.5.1"),
        ] {
            assert_eq!(version_from_url(url).as_deref(), Some(want), "{url}");
        }
    }

    #[test]
    fn url_versions() {
        let u = "https://github.com/crmne/tonepush/releases/download/v0.13.0/tonepush-v0.13.0-macos-universal.tar.gz";
        assert_eq!(version_from_url(u).as_deref(), Some("0.13.0"));
        assert_eq!(
            version_from_url("https://x.org/wget-1.25.0.tar.gz").as_deref(),
            Some("1.25.0")
        );
        assert_eq!(
            version_from_url(
                "https://releases.hashicorp.com/vault/2.2.2/vault_2.2.2_darwin_arm64.zip"
            )
            .as_deref(),
            Some("64")
        );
    }
}
