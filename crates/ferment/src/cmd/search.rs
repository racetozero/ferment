//! `search` / `-S`: substring or `/regex/` search over formula names and
//! aliases and cask tokens, with brew's spell-checker suggestions; and the
//! description search shared with `desc -s/-n/-d` and `search --desc`.

use super::Ctx;
use crate::args::Args;
use anyhow::{Result, bail};
use ferment_core::config::Paths;
use ferment_core::index::Index;
use ferment_core::query::installed;
use ferment_core::query::names::{self, Only};
use ferment_core::query::{spell, term};
use ferment_core::version::Version;
use regex::Regex;
use std::collections::HashSet;
use std::io::Write as _;

/// A substring query (brew simplifies both sides) or a `/regex/`.
pub enum Query {
    Text(String),
    Regex(Regex),
}

impl Query {
    pub fn parse(text: &str) -> Result<Query> {
        if text.len() >= 2
            && let Some(inner) = text
                .strip_prefix('/')
                .and_then(|rest| rest.strip_suffix('/'))
        {
            return match Regex::new(inner) {
                Ok(regex) => Ok(Query::Regex(regex)),
                Err(error) => bail!(
                    "{text} is not a valid regex: {error}. Fix the pattern between the slashes"
                ),
            };
        }
        Ok(Query::Text(simplify(text)))
    }

    pub fn matches(&self, candidate: &str) -> bool {
        match self {
            Query::Text(simple) => {
                if candidate.is_ascii() {
                    // Simplify into a stack buffer: names are short ASCII.
                    let mut buffer = [0u8; 256];
                    let mut len = 0;
                    for byte in candidate.bytes() {
                        let byte = byte.to_ascii_lowercase();
                        if (byte.is_ascii_lowercase()
                            || byte.is_ascii_digit()
                            || byte == b'@'
                            || byte == b'+')
                            && len < buffer.len()
                        {
                            buffer[len] = byte;
                            len += 1;
                        }
                    }
                    if len < buffer.len() {
                        return memchr_contains(&buffer[..len], simple.as_bytes());
                    }
                }
                simplify(candidate).contains(simple.as_str())
            }
            Query::Regex(regex) => regex.is_match(candidate),
        }
    }
}

fn memchr_contains(haystack: &[u8], needle: &[u8]) -> bool {
    needle.is_empty()
        || haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

/// brew's `simplify_string`: lower case, only `[a-z0-9@+]` kept.
fn simplify(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .filter(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || *ch == '@' || *ch == '+')
        .collect()
}

/// Ruby's `String#inspect` for the "No formulae or casks found" error.
fn inspect(text: &str) -> String {
    let mut out = String::from("\"");
    for ch in text.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '#' => out.push('#'),
            ch if ch.is_control() => out.push_str(&format!("\\x{:02X}", ch as u32)),
            ch => out.push(ch),
        }
    }
    out.push('"');
    out
}

/// Whether the record of a formula declares `depends_on :linux` (on macOS)
/// or `depends_on :macos` (on Linux), so it cannot be installed here.
fn wrong_platform(index: &Index, id: u32, macos: bool) -> bool {
    let Ok(bytes) = index.formula_json(id) else {
        return false;
    };
    let marker: &[u8] = if macos { b"\":linux\"" } else { b"\":macos\"" };
    if !memchr_contains(&bytes, marker) {
        return false;
    }
    #[derive(serde::Deserialize)]
    struct Deps {
        #[serde(default)]
        stable_dependencies: Vec<serde_json::Value>,
    }
    let wanted = if macos { ":linux" } else { ":macos" };
    serde_json::from_slice::<Deps>(&bytes).is_ok_and(|deps| {
        deps.stable_dependencies.iter().any(|dep| match dep {
            serde_json::Value::String(name) => name == wanted,
            serde_json::Value::Object(map) => map.contains_key(wanted),
            _ => false,
        })
    })
}

fn decorate(name: &str, installed: bool, deprecated: bool, disabled: bool) -> String {
    let base = if installed {
        term::pretty_installed(name)
    } else {
        name.to_owned()
    };
    format!("{base}{}", term::lifecycle_suffix(deprecated, disabled))
}

/// brew's `fuzzy_search_full_names`: the names that `raw` is a likely
/// misspelling of, with or without their tap. A name in several taps is
/// listed once for each.
fn full_names_like(core: &[&str], taps: &[names::TapItem], raw: &str) -> Vec<String> {
    let full_names: Vec<String> = taps.iter().map(|item| item.full_name()).collect();
    // Equally close words keep this order.
    let mut seen: HashSet<&str> = HashSet::new();
    let words: Vec<&str> = core
        .iter()
        .copied()
        .chain(taps.iter().map(|item| item.name.as_str()))
        .chain(full_names.iter().map(String::as_str))
        .filter(|word| seen.insert(word))
        .collect();
    let mut found = Vec::new();
    for word in spell::correct(words, raw) {
        if core.contains(&word) || word.contains('/') {
            found.push(word.to_owned());
        }
        found.extend(
            taps.iter()
                .filter(|item| item.name == word)
                .map(|item| item.full_name()),
        );
    }
    found
}

fn search_formulae(index: &Index, paths: &Paths, query: &Query, raw: &str) -> Vec<String> {
    let tap_items = names::tap_items(paths, false);
    let macos = cfg!(target_os = "macos");
    // `user/repo/name`: exactly that formula.
    if matches!(query, Query::Text(_)) && raw.matches('/').count() == 2 {
        let wanted = raw.to_lowercase();
        return tap_items
            .iter()
            .filter(|item| item.full_name() == wanted)
            .map(|item| item.full_name())
            .collect();
    }
    let mut results: Vec<String> = Vec::new();
    let mut aliases: HashSet<String> = HashSet::new();
    for id in 0..index.formula_count() {
        let name = index.formula_name(id);
        if query.matches(name) {
            results.push(name.to_owned());
        }
    }
    results.extend(
        tap_items
            .iter()
            .map(|item| item.full_name())
            .filter(|full| query.matches(full)),
    );
    for (alias, _) in index.formula_alias_pairs() {
        aliases.insert(alias.to_owned());
        if query.matches(alias) {
            results.push(alias.to_owned());
        }
    }
    results.sort_by(|a, b| {
        let (a_base, a_version) = a.split_once('@').unwrap_or((a, "0"));
        let (b_base, b_version) = b.split_once('@').unwrap_or((b, "0"));
        a_base
            .cmp(b_base)
            .then_with(|| Version::new(a_version).compare(&Version::new(b_version)))
    });
    if let Query::Text(_) = query {
        let mut dictionary: Vec<&str> = (0..index.formula_count())
            .map(|id| index.formula_name(id))
            .collect();
        dictionary.extend(index.formula_alias_pairs().map(|(alias, _)| alias));
        for full in full_names_like(&dictionary, &tap_items, raw) {
            if !results.contains(&full) {
                results.push(full);
            }
        }
    }
    let listed: HashSet<String> = results.iter().cloned().collect();
    let installed: HashSet<String> = ferment_core::cellar::installed_formulae(paths)
        .into_iter()
        .collect();
    // With many hits, find the few records that name the other platform in
    // one sequential pass instead of reading every record.
    let marker: &[u8] = if macos { b"\":linux\"" } else { b"\":macos\"" };
    let suspects: Option<HashSet<u32>> = (results.len() > 64)
        .then(|| index.formulae_containing(marker).ok())
        .flatten()
        .map(|ids| ids.into_iter().collect());
    results
        .iter()
        .filter_map(|name| {
            let id = match index.resolve_formula(name) {
                Some(id) => id,
                None => return (!aliases.contains(name)).then(|| name.clone()),
            };
            let target = index.formula_name(id);
            if aliases.contains(name) && listed.contains(target) {
                return None;
            }
            // A rack from another tap under the same name does not install
            // the core formula.
            let installed =
                installed.contains(target) && installed::core_rack(paths, target).is_some();
            let suspect = suspects
                .as_ref()
                .is_none_or(|suspects| suspects.contains(&id));
            if !installed && suspect && wrong_platform(index, id, macos) {
                return None;
            }
            let flags = index.formula_flags(id);
            Some(decorate(
                name,
                installed,
                flags & ferment_core::index::formula_flags::DEPRECATED != 0,
                flags & ferment_core::index::formula_flags::DISABLED != 0,
            ))
        })
        .collect()
}

fn search_casks(index: &Index, paths: &Paths, query: &Query, raw: &str) -> Vec<String> {
    let tap_items = names::tap_items(paths, true);
    if matches!(query, Query::Text(_)) && raw.matches('/').count() == 2 {
        let wanted = raw.to_lowercase();
        return tap_items
            .iter()
            .filter(|item| item.full_name() == wanted)
            .map(|item| item.full_name())
            .collect();
    }
    let tap_tokens: Vec<String> = tap_items.iter().map(|item| item.full_name()).collect();
    let core: Vec<&str> = (0..index.cask_count())
        .map(|id| index.cask_token(id))
        .collect();
    let mut tokens = core.clone();
    tokens.extend(tap_tokens.iter().map(String::as_str));
    let similar = match query {
        Query::Text(_) => full_names_like(&core, &tap_items, raw),
        Query::Regex(_) => Vec::new(),
    };
    let mut results: Vec<&str> = tokens
        .iter()
        .copied()
        .filter(|token| query.matches(token))
        .chain(similar.iter().map(String::as_str))
        .collect();
    results.sort_unstable();
    results.dedup();
    let installed_casks: HashSet<String> = installed::casks(paths)
        .into_iter()
        .map(|cask| cask.token)
        .collect();
    results
        .into_iter()
        .map(|token| match index.cask_id(token) {
            Some(id) => {
                let flags = index.cask_flags(id);
                decorate(
                    token,
                    installed_casks.contains(token)
                        && ferment_core::cask::state::third_party_tap(paths, token).is_none(),
                    flags & ferment_core::index::cask_flags::DEPRECATED != 0,
                    flags & ferment_core::index::cask_flags::DISABLED != 0,
                )
            }
            None => decorate(
                token,
                installed_casks.contains(installed::short_name(token))
                    && ferment_core::cask::state::installed_tap_full_name(
                        paths,
                        installed::short_name(token),
                    )
                    .as_deref()
                        == Some(token),
                false,
                false,
            ),
        })
        .collect()
}

/// Which field `desc` searches.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Field {
    Name,
    Description,
    Either,
}

/// brew's `Search.search_descriptions`: `==> Formulae` with `name: desc`
/// lines, a blank line, then `==> Casks` with `token: (Names) desc` lines.
pub fn search_descriptions(
    ctx: &mut Ctx,
    query: &Query,
    field: Field,
    only: Only,
    show_missing: bool,
) -> Result<()> {
    let paths = ctx.config.paths.clone();
    let index = ctx.index()?;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    let tty = term::stdout_is_tty();
    let hit = |name: &str, desc: &str| match field {
        Field::Name => query.matches(name),
        Field::Description => query.matches(desc),
        Field::Either => query.matches(name) || query.matches(desc),
    };
    if only.formulae() {
        writeln!(out, "{}", term::ohai_title("Formulae"))?;
        for id in 0..index.formula_count() {
            let name = index.formula_name(id);
            let desc = index.formula_desc(id);
            if hit(name, desc) {
                let shown = if tty && installed::rack_installed(&paths, name) {
                    term::pretty_installed(name)
                } else {
                    name.to_owned()
                };
                writeln!(out, "{shown}: {desc}")?;
            }
        }
    }
    if !only.casks() {
        out.flush()?;
        return Ok(());
    }
    if only == Only::Any {
        writeln!(out)?;
    }
    writeln!(out, "{}", term::ohai_title("Casks"))?;
    for id in 0..index.cask_count() {
        let token = index.cask_token(id);
        let desc = index.cask_desc(id);
        let quick = match field {
            Field::Description => query.matches(desc),
            _ => hit(token, desc) || query.matches(index.cask_name(id)),
        };
        // Display names beyond the first are only in the record.
        let record = if quick || field != Field::Description {
            index.cask_record(id).ok()
        } else {
            None
        };
        let all_names = record.as_ref().map_or_else(
            || index.cask_name(id).to_owned(),
            |record| record.names.join(", "),
        );
        let matched = quick
            || (field != Field::Description
                && record
                    .as_ref()
                    .is_some_and(|r| r.names.iter().any(|n| query.matches(n))));
        if !matched {
            continue;
        }
        if desc.is_empty() && !show_missing {
            continue;
        }
        let desc = if desc.is_empty() {
            "[no description]"
        } else {
            desc
        };
        let shown = if tty && installed::InstalledCask::read(&paths, token).is_some() {
            term::pretty_installed(token)
        } else {
            token.to_owned()
        };
        if all_names.is_empty() {
            writeln!(out, "{shown}: {desc}")?;
        } else {
            writeln!(out, "{shown}: ({all_names}) {desc}")?;
        }
    }
    out.flush()?;
    Ok(())
}

pub fn search(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let desc = args.flag(&["--desc"]);
    let only = Only::from_flags(
        args.flag(&["--formula", "--formulae"]),
        args.flag(&["--cask", "--casks"]),
    )
    .map_err(anyhow::Error::msg)?;
    for remote in [
        "--pull-request",
        "--open",
        "--closed",
        "--repology",
        "--macports",
        "--fink",
        "--opensuse",
        "--fedora",
        "--archlinux",
        "--debian",
        "--ubuntu",
    ] {
        if args.flag(&[remote]) {
            bail!(
                "`fm search {remote}` searches a website and is not implemented in this version of ferment yet. Update with `fm self-update`"
            );
        }
    }
    let named = args.named()?;
    if named.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 text or regex argument. Run `fm search TEXT` or `fm search /REGEX/`"
        );
    }
    let raw = named.join(" ");
    let query = Query::parse(&raw)?;
    if desc {
        search_descriptions(ctx, &query, Field::Description, only, true)?;
        return Ok(0);
    }
    let paths = ctx.config.paths.clone();
    let index = ctx.index()?;
    let formulae = if only.formulae() {
        search_formulae(index, &paths, &query, &raw)
    } else {
        Vec::new()
    };
    let casks = if only.casks() {
        search_casks(index, &paths, &query, &raw)
    } else {
        Vec::new()
    };
    let tty = term::stdout_is_tty() && !ctx.quiet;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for (title, items) in [("Formulae", &formulae), ("Casks", &casks)] {
        if items.is_empty() {
            continue;
        }
        if title == "Casks" && !formulae.is_empty() {
            writeln!(out)?;
        }
        if tty {
            writeln!(out, "{}", term::ohai_title(title))?;
            write!(out, "{}", term::columns(items))?;
        } else {
            for item in items.iter() {
                writeln!(out, "{item}")?;
            }
        }
    }
    if ctx.verbose {
        writeln!(
            out,
            "Use `fm desc` to list packages with a short description."
        )?;
    }
    out.flush()?;
    drop(out);
    if term::stdout_is_tty()
        && !raw.starts_with('/')
        && [
            '\\', '|', '(', ')', '[', ']', '{', '}', '^', '$', '*', '+', '?',
        ]
        .iter()
        .any(|ch| raw.contains(*ch))
    {
        ferment_core::ui::warn(
            "Did you mean to perform a regular expression search?\nSurround your query with /slashes/ to search locally by regex.",
        );
    }
    if formulae.is_empty() && casks.is_empty() {
        bail!("No formulae or casks found for {}.", inspect(&raw));
    }
    Ok(0)
}
