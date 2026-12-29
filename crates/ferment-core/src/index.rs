//! A compact binary index over the Homebrew packages payload.
//!
//! `fm update` parses the 16 MB JSON payload once and writes one file:
//!
//! ```text
//! header | strings | formula table | dependency table | cask table |
//! alias/rename/migration tables | metadata JSON | payload JSON
//! ```
//!
//! Every query reads the small tables (about 1.5 MB) with one `read` call,
//! answers name, version, description and dependency questions from them, and
//! reads one record's JSON from the payload region with a positioned read only
//! when it needs the full record. All integers are little-endian `u32` unless
//! noted.

use crate::api::{self, CaskRecord, DepTags, FormulaRecord};
use crate::config::Platform;
use anyhow::{Context as _, Result, bail};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{Seek as _, SeekFrom, Write as _};
use std::ops::Range;
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};

const MAGIC: &[u8; 8] = b"FMIDX\0\0\x05";

#[derive(Clone, Copy)]
#[repr(usize)]
enum Section {
    Strings,
    Formulae,
    Deps,
    Casks,
    Aliases,
    FormulaRenames,
    CaskRenames,
    FormulaMigrations,
    CaskMigrations,
    /// Descriptions, kept apart so lookups that never show one never read them.
    Text,
    Meta,
    Payload,
}
const SECTION_COUNT: usize = 12;
/// magic + source size + source mtime + section table.
const HEADER_LEN: usize = 8 + 8 + 8 + SECTION_COUNT * 16;

const FORMULA_FIELDS: usize = 14;
const FORMULA_STRIDE: usize = FORMULA_FIELDS * 4;
const CASK_FIELDS: usize = 11;
const CASK_STRIDE: usize = CASK_FIELDS * 4;
const DEP_STRIDE: usize = 16;
const PAIR_STRIDE: usize = 16;

/// Bit flags stored per formula.
pub mod formula_flags {
    pub const HAS_BOTTLE: u32 = 1;
    pub const KEG_ONLY: u32 = 2;
    pub const DEPRECATED: u32 = 4;
    pub const DISABLED: u32 = 8;
    /// The record has the member `oldnames`.
    pub const HAS_OLD_NAMES: u32 = 16;
    /// The record has a member that starts with `service_`.
    pub const HAS_SERVICE: u32 = 32;
    /// The record has the key `:linux` somewhere.
    pub const MENTIONS_LINUX: u32 = 64;
    /// The record has the key `:macos` somewhere.
    pub const MENTIONS_MACOS: u32 = 128;
}

/// Bit flags stored per cask.
pub mod cask_flags {
    pub const AUTO_UPDATES: u32 = 1;
    pub const DEPRECATED: u32 = 2;
    pub const DISABLED: u32 = 4;
    pub const VERSION_LATEST: u32 = 8;
}

/// Metadata written next to the tables.
#[derive(Debug, Clone, Default, serde::Serialize, Deserialize)]
pub struct IndexMeta {
    pub bottle_tag: String,
    pub generated_at: u64,
    pub homebrew_version: String,
    pub formula_tap_git_head: String,
    pub cask_tap_git_head: String,
}

/// A formula's id: its position in the sorted formula table.
pub type FormulaId = u32;
pub type CaskId = u32;

/// The opened index. Cheap to open: one header read. Each table is read
/// whole the first time a lookup needs it, so a command only pays (in time
/// and memory) for the tables it uses.
pub struct Index {
    file: File,
    /// `(offset, length)` of every section in the file.
    ranges: [(u64, u64); SECTION_COUNT],
    loaded: [std::sync::OnceLock<Vec<u8>>; SECTION_COUNT],
    strings: std::sync::OnceLock<String>,
    text: std::sync::OnceLock<String>,
    payload: Range<u64>,
    pub meta: IndexMeta,
}

/// One dependency edge from the table.
#[derive(Debug, Clone, Copy)]
pub struct DepEdge<'a> {
    pub name: &'a str,
    /// The target formula, when it is a core formula.
    pub id: Option<FormulaId>,
    pub tags: DepTags,
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    let mut word = [0u8; 8];
    word.copy_from_slice(&bytes[at..at + 8]);
    u64::from_le_bytes(word)
}

impl Index {
    /// Open the index file at `path`.
    pub fn open(path: &Path) -> Result<Index> {
        let file = File::open(path)
            .with_context(|| format!("open the package index {}", path.display()))?;
        let mut header = [0u8; HEADER_LEN];
        file.read_exact_at(&mut header, 0)
            .with_context(|| format!("read the package index header of {}", path.display()))?;
        if &header[..8] != MAGIC {
            bail!(
                "{} is not a ferment index of this version. Run `fm update` to rebuild it",
                path.display()
            );
        }
        let mut raw = [(0u64, 0u64); SECTION_COUNT];
        for (slot, entry) in raw.iter_mut().enumerate() {
            let at = 24 + slot * 16;
            *entry = (u64_at(&header, at), u64_at(&header, at + 8));
        }
        let file_len = file
            .metadata()
            .with_context(|| format!("read the size of {}", path.display()))?
            .len();
        if raw
            .iter()
            .any(|(offset, len)| offset.checked_add(*len).is_none_or(|end| end > file_len))
        {
            bail!(
                "{} is truncated. Run `fm update` to rebuild it",
                path.display()
            );
        }
        let (payload_offset, payload_len) = raw[Section::Payload as usize];
        let index = Index {
            file,
            ranges: raw,
            loaded: Default::default(),
            strings: Default::default(),
            text: Default::default(),
            payload: payload_offset..payload_offset + payload_len,
            meta: IndexMeta::default(),
        };
        let meta = serde_json::from_slice(index.section(Section::Meta)).unwrap_or_default();
        Ok(Index { meta, ..index })
    }

    /// The size and modification time of the signed file this index was built
    /// from, used to detect that `brew update` replaced it.
    pub fn source_fingerprint(path: &Path) -> Option<(u64, u64)> {
        let file = File::open(path).ok()?;
        let mut header = [0u8; 24];
        file.read_exact_at(&mut header, 0).ok()?;
        if &header[..8] != MAGIC {
            return None;
        }
        Some((u64_at(&header, 8), u64_at(&header, 16)))
    }

    fn section(&self, section: Section) -> &[u8] {
        self.loaded[section as usize].get_or_init(|| self.read_section(section))
    }

    fn read_section(&self, section: Section) -> Vec<u8> {
        let (offset, len) = self.ranges[section as usize];
        let mut bytes = vec![0u8; len as usize];
        // `open` checked that every section lies inside the file; a read
        // error now (the file was replaced mid-command) reads as empty,
        // which makes lookups find nothing rather than wrong data.
        if self.file.read_exact_at(&mut bytes, offset).is_err() {
            bytes.clear();
        }
        bytes
    }

    /// A section that was written from `&str` values. It is checked once as
    /// a whole, because a search looks at every string in it.
    fn read_strings(&self, section: Section) -> String {
        String::from_utf8(self.read_section(section)).unwrap_or_default()
    }

    fn string(&self, offset: u32, len: u32) -> &str {
        self.strings
            .get_or_init(|| self.read_strings(Section::Strings))
            .get(offset as usize..offset as usize + len as usize)
            .unwrap_or("")
    }

    fn text(&self, offset: u32, len: u32) -> &str {
        self.text
            .get_or_init(|| self.read_strings(Section::Text))
            .get(offset as usize..offset as usize + len as usize)
            .unwrap_or("")
    }

    pub fn formula_count(&self) -> u32 {
        (self.section(Section::Formulae).len() / FORMULA_STRIDE) as u32
    }

    pub fn cask_count(&self) -> u32 {
        (self.section(Section::Casks).len() / CASK_STRIDE) as u32
    }

    fn formula_field(&self, id: FormulaId, field: usize) -> u32 {
        u32_at(
            self.section(Section::Formulae),
            id as usize * FORMULA_STRIDE + field * 4,
        )
    }

    fn cask_field(&self, id: CaskId, field: usize) -> u32 {
        u32_at(
            self.section(Section::Casks),
            id as usize * CASK_STRIDE + field * 4,
        )
    }

    pub fn formula_name(&self, id: FormulaId) -> &str {
        self.string(self.formula_field(id, 0), self.formula_field(id, 1))
    }

    pub fn formula_desc(&self, id: FormulaId) -> &str {
        self.text(self.formula_field(id, 2), self.formula_field(id, 3))
    }

    pub fn formula_version(&self, id: FormulaId) -> &str {
        self.string(self.formula_field(id, 4), self.formula_field(id, 5))
    }

    pub fn formula_revision(&self, id: FormulaId) -> u32 {
        self.formula_field(id, 6)
    }

    pub fn formula_version_scheme(&self, id: FormulaId) -> u32 {
        self.formula_field(id, 7)
    }

    pub fn formula_flags(&self, id: FormulaId) -> u32 {
        self.formula_field(id, 12)
    }

    pub fn formula_rebuild(&self, id: FormulaId) -> u32 {
        self.formula_field(id, 13)
    }

    /// `1.25.0_2` style package version.
    pub fn formula_pkg_version(&self, id: FormulaId) -> String {
        let revision = self.formula_revision(id);
        if revision > 0 {
            format!("{}_{revision}", self.formula_version(id))
        } else {
            self.formula_version(id).to_owned()
        }
    }

    pub fn formula_deps(&self, id: FormulaId) -> impl Iterator<Item = DepEdge<'_>> + '_ {
        let start = self.formula_field(id, 10) as usize;
        let count = self.formula_field(id, 11) as usize;
        let deps = self.section(Section::Deps);
        (start..start + count).map(move |slot| {
            let at = slot * DEP_STRIDE;
            let target = u32_at(deps, at + 8);
            let name = self.string(u32_at(deps, at), u32_at(deps, at + 4));
            DepEdge {
                // An alias (`python` from `uses_from_macos` on Linux) or a
                // rename resolves to its formula, as brew's Formulary does.
                id: (target != u32::MAX)
                    .then_some(target)
                    .or_else(|| self.resolve_formula(name)),
                name,
                tags: DepTags(u32_at(deps, at + 12) as u8),
            }
        })
    }

    /// Binary search the sorted formula table.
    pub fn formula_id(&self, name: &str) -> Option<FormulaId> {
        let mut low = 0u32;
        let mut high = self.formula_count();
        while low < high {
            let mid = low + (high - low) / 2;
            match self.formula_name(mid).cmp(name) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => return Some(mid),
            }
        }
        None
    }

    pub fn cask_token(&self, id: CaskId) -> &str {
        self.string(self.cask_field(id, 0), self.cask_field(id, 1))
    }

    pub fn cask_name(&self, id: CaskId) -> &str {
        self.string(self.cask_field(id, 2), self.cask_field(id, 3))
    }

    pub fn cask_desc(&self, id: CaskId) -> &str {
        self.text(self.cask_field(id, 4), self.cask_field(id, 5))
    }

    pub fn cask_version(&self, id: CaskId) -> &str {
        self.string(self.cask_field(id, 6), self.cask_field(id, 7))
    }

    pub fn cask_flags(&self, id: CaskId) -> u32 {
        self.cask_field(id, 10)
    }

    pub fn cask_id(&self, token: &str) -> Option<CaskId> {
        let mut low = 0u32;
        let mut high = self.cask_count();
        while low < high {
            let mid = low + (high - low) / 2;
            match self.cask_token(mid).cmp(token) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => return Some(mid),
            }
        }
        None
    }

    fn pair_lookup(&self, section: Section, key: &str) -> Option<&str> {
        let table = self.section(section);
        let count = table.len() / PAIR_STRIDE;
        let key_at = |slot: usize| {
            let at = slot * PAIR_STRIDE;
            self.string(u32_at(table, at), u32_at(table, at + 4))
        };
        let mut low = 0;
        let mut high = count;
        while low < high {
            let mid = low + (high - low) / 2;
            match key_at(mid).cmp(key) {
                std::cmp::Ordering::Less => low = mid + 1,
                std::cmp::Ordering::Greater => high = mid,
                std::cmp::Ordering::Equal => {
                    let at = mid * PAIR_STRIDE;
                    return Some(self.string(u32_at(table, at + 8), u32_at(table, at + 12)));
                }
            }
        }
        None
    }

    pub fn formula_alias(&self, alias: &str) -> Option<&str> {
        self.pair_lookup(Section::Aliases, alias)
    }

    pub fn formula_rename(&self, old: &str) -> Option<&str> {
        self.pair_lookup(Section::FormulaRenames, old)
    }

    pub fn cask_rename(&self, old: &str) -> Option<&str> {
        self.pair_lookup(Section::CaskRenames, old)
    }

    pub fn formula_migration(&self, name: &str) -> Option<&str> {
        self.pair_lookup(Section::FormulaMigrations, name)
    }

    pub fn cask_migration(&self, token: &str) -> Option<&str> {
        self.pair_lookup(Section::CaskMigrations, token)
    }

    /// All aliases that point at `name`.
    pub fn aliases_of(&self, name: &str) -> Vec<&str> {
        let table = self.section(Section::Aliases);
        (0..table.len() / PAIR_STRIDE)
            .filter_map(|slot| {
                let at = slot * PAIR_STRIDE;
                let target = self.string(u32_at(table, at + 8), u32_at(table, at + 12));
                (target == name).then(|| self.string(u32_at(table, at), u32_at(table, at + 4)))
            })
            .collect()
    }

    /// Resolve a user-supplied formula name: exact name, `homebrew/core/`
    /// prefix, alias, then rename.
    pub fn resolve_formula(&self, name: &str) -> Option<FormulaId> {
        let name = name.strip_prefix("homebrew/core/").unwrap_or(name);
        let lower;
        let name = if name.bytes().any(|b| b.is_ascii_uppercase()) {
            lower = name.to_ascii_lowercase();
            lower.as_str()
        } else {
            name
        };
        self.formula_id(name)
            .or_else(|| {
                self.formula_alias(name)
                    .and_then(|target| self.formula_id(target))
            })
            .or_else(|| {
                self.formula_rename(name)
                    .and_then(|target| self.formula_id(target))
            })
    }

    pub fn resolve_cask(&self, token: &str) -> Option<CaskId> {
        let token = token.strip_prefix("homebrew/cask/").unwrap_or(token);
        let lower;
        let token = if token.bytes().any(|b| b.is_ascii_uppercase()) {
            lower = token.to_ascii_lowercase();
            lower.as_str()
        } else {
            token
        };
        self.cask_id(token).or_else(|| {
            self.cask_rename(token)
                .and_then(|target| self.cask_id(target))
        })
    }

    fn payload_bytes(&self, offset: u32, len: u32) -> Result<Vec<u8>> {
        let mut bytes = vec![0u8; len as usize];
        let at = self.payload.start + u64::from(offset);
        if at + u64::from(len) > self.payload.end {
            bail!("the package index payload is truncated. Run `fm update` to rebuild it");
        }
        self.file
            .read_exact_at(&mut bytes, at)
            .context("read a record from the package index payload")?;
        Ok(bytes)
    }

    /// The raw JSON of a formula record.
    pub fn formula_json(&self, id: FormulaId) -> Result<Vec<u8>> {
        self.payload_bytes(self.formula_field(id, 8), self.formula_field(id, 9))
    }

    pub fn formula_record(&self, id: FormulaId) -> Result<FormulaRecord> {
        let bytes = self.formula_json(id)?;
        serde_json::from_slice(&bytes)
            .with_context(|| format!("parse the API record of formula {}", self.formula_name(id)))
    }

    pub fn cask_json(&self, id: CaskId) -> Result<Vec<u8>> {
        self.payload_bytes(self.cask_field(id, 8), self.cask_field(id, 9))
    }

    pub fn cask_record(&self, id: CaskId) -> Result<CaskRecord> {
        let bytes = self.cask_json(id)?;
        serde_json::from_slice(&bytes)
            .with_context(|| format!("parse the API record of cask {}", self.cask_token(id)))
    }

    /// The display names of a cask. Reads less than [`Index::cask_record`].
    pub fn cask_names(&self, id: CaskId) -> Result<Vec<String>> {
        #[derive(Deserialize)]
        struct Names {
            #[serde(default)]
            names: Vec<String>,
        }
        let names: Names = serde_json::from_slice(&self.cask_json(id)?)
            .with_context(|| format!("parse the API record of cask {}", self.cask_token(id)))?;
        Ok(names.names)
    }

    /// Formulae that list `id` as a dependency (any tag), in table order.
    pub fn formula_dependents(
        &self,
        id: FormulaId,
    ) -> impl Iterator<Item = (FormulaId, DepTags)> + '_ {
        (0..self.formula_count()).filter_map(move |candidate| {
            self.formula_deps(candidate)
                .find(|edge| edge.id == Some(id))
                .map(|edge| (candidate, edge.tags))
        })
    }

    /// Point an existing index at a re-touched source file without
    /// rebuilding it. Used after a `304 Not Modified` response.
    pub fn rewrite_source_fingerprint(path: &Path, source: (u64, u64)) -> Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(path)
            .with_context(|| format!("open {} to update its fingerprint", path.display()))?;
        file.seek(SeekFrom::Start(8))?;
        file.write_all(&source.0.to_le_bytes())?;
        file.write_all(&source.1.to_le_bytes())?;
        Ok(())
    }
}

/// Where ferment keeps its index for one bottle tag.
pub fn index_path(api_cache: &Path, tag: &str) -> PathBuf {
    api_cache
        .join("internal")
        .join(format!("packages.{tag}.fmidx"))
}

/// Where the signed API file lives; the same path `brew` uses.
pub fn jws_path(api_cache: &Path, tag: &str) -> PathBuf {
    api_cache
        .join("internal")
        .join(format!("packages.{tag}.jws.json"))
}

// ---------------------------------------------------------------------------
// Building

#[derive(Deserialize)]
struct Envelope<'a> {
    #[serde(borrow)]
    payload: Cow<'a, str>,
    #[serde(default)]
    signatures: Vec<Signature>,
}

#[derive(Deserialize)]
struct Signature {
    protected: String,
    signature: String,
    #[serde(default)]
    header: Option<SignatureHeader>,
}

#[derive(Deserialize)]
struct SignatureHeader {
    kid: Option<String>,
}

#[derive(Deserialize)]
struct Payload<'a> {
    #[serde(default)]
    metadata: Option<PayloadMeta>,
    #[serde(borrow)]
    formulae: BTreeMap<Cow<'a, str>, &'a RawValue>,
    #[serde(borrow)]
    casks: BTreeMap<Cow<'a, str>, &'a RawValue>,
    #[serde(default, borrow)]
    formula_aliases: BTreeMap<Cow<'a, str>, Cow<'a, str>>,
    #[serde(default, borrow)]
    formula_renames: BTreeMap<Cow<'a, str>, Cow<'a, str>>,
    #[serde(default, borrow)]
    cask_renames: BTreeMap<Cow<'a, str>, Cow<'a, str>>,
    #[serde(default, borrow)]
    formula_tap_migrations: BTreeMap<Cow<'a, str>, Cow<'a, str>>,
    #[serde(default, borrow)]
    cask_tap_migrations: BTreeMap<Cow<'a, str>, Cow<'a, str>>,
    #[serde(default)]
    formula_tap_git_head: Option<String>,
    #[serde(default)]
    cask_tap_git_head: Option<String>,
}

#[derive(Deserialize, Default)]
struct PayloadMeta {
    #[serde(default)]
    homebrew_version: String,
    #[serde(default)]
    bottle_tag: String,
    #[serde(default)]
    generated_at: u64,
}

/// The few formula fields the tables need.
#[derive(Deserialize, Default)]
#[serde(default)]
struct FormulaLite<'a> {
    #[serde(borrow)]
    desc: Option<Cow<'a, str>>,
    #[serde(borrow)]
    stable_version: Option<Cow<'a, str>>,
    revision: u32,
    version_scheme: u32,
    bottle_rebuild: u32,
    bottle_checksum: Option<&'a RawValue>,
    keg_only_args: Option<Vec<serde_json::Value>>,
    deprecate_args: Option<serde_json::Value>,
    disable_args: Option<serde_json::Value>,
    stable_dependencies: Vec<serde_json::Value>,
    stable_uses_from_macos: Vec<serde_json::Value>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CaskLite<'a> {
    #[serde(borrow)]
    names: Vec<Cow<'a, str>>,
    #[serde(borrow)]
    desc: Option<Cow<'a, str>>,
    #[serde(borrow)]
    version: Option<Cow<'a, str>>,
    auto_updates: Option<bool>,
    deprecate_args: Option<serde_json::Value>,
    disable_args: Option<serde_json::Value>,
}

/// Verify the JWS envelope's Homebrew signature and return the payload.
pub fn verify_jws(envelope_bytes: &[u8]) -> Result<String> {
    signed_payload(envelope_bytes, false)
}

// Receipt maintenance can check a single signed record without trusting or
// rebuilding a writable index. Use the record under its exact token.
pub(crate) fn verified_cask(bytes: &[u8], tag: &str, token: &str) -> Result<CaskRecord> {
    let payload = signed_payload(bytes, true)?;
    let parsed: Payload<'_> = serde_json::from_str(&payload)?;
    if parsed.metadata.is_none_or(|meta| meta.bottle_tag != tag) {
        bail!("the package catalog is for a different platform");
    }
    let raw = parsed
        .casks
        .get(token)
        .context("cask missing from signed catalog")?;
    Ok(serde_json::from_str(raw.get())?)
}

fn signed_payload(envelope_bytes: &[u8], strict: bool) -> Result<String> {
    let envelope: Envelope<'_> = serde_json::from_slice(envelope_bytes)
        .context("parse the signed Homebrew API file (expected a JWS JSON envelope)")?;
    let signature = envelope
        .signatures
        .iter()
        .find(|signature| {
            signature.header.as_ref().and_then(|header| header.kid.as_deref()) == Some("homebrew-1")
        })
        .or_else(|| if strict { None } else { envelope.signatures.first() })
        .context("the Homebrew API file has no signature. Run `fm update` again; set HOMEBREW_API_DOMAIN only to a mirror that serves signed files")?;
    if strict {
        crate::jws::check_critical_header(&signature.protected)?;
    }
    crate::jws::verify_ps512(
        &signature.protected,
        &signature.signature,
        envelope.payload.as_bytes(),
    )?;
    Ok(envelope.payload.into_owned())
}

struct Builder {
    strings: Vec<u8>,
    string_ids: HashMap<String, (u32, u32)>,
    text: Vec<u8>,
}

impl Builder {
    /// Append a description to the `Text` section.
    fn text(&mut self, text: &str) -> (u32, u32) {
        let entry = (self.text.len() as u32, text.len() as u32);
        self.text.extend_from_slice(text.as_bytes());
        entry
    }

    fn intern(&mut self, text: &str) -> (u32, u32) {
        if let Some(found) = self.string_ids.get(text) {
            return *found;
        }
        let entry = (self.strings.len() as u32, text.len() as u32);
        self.strings.extend_from_slice(text.as_bytes());
        // Interning short, repeated strings (dependency names, versions)
        // saves most of the table size; long descriptions are rarely repeated.
        if text.len() <= 64 {
            self.string_ids.insert(text.to_owned(), entry);
        }
        entry
    }
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn offset_of(payload: &str, part: &str) -> u32 {
    (part.as_ptr() as usize - payload.as_ptr() as usize) as u32
}

/// Whether a `uses_from_macos` dependency is needed on this platform.
pub(crate) fn uses_from_macos_needed(platform: &Platform, since: Option<&str>) -> bool {
    if !platform.is_macos() {
        return true;
    }
    let Some(since) = since else { return false };
    let Some(running) = platform.macos_version.map(|(major, _)| major) else {
        return false;
    };
    let since_major = crate::config::MACOS_CODENAMES
        .iter()
        .find(|(_, name)| *name == since)
        .map(|(version, _)| *version);
    since_major.is_some_and(|since_major| running < since_major)
}

/// Build the index of a verified payload and write it to `path`. `source` is
/// the fingerprint of the signed file ([`Index::source_fingerprint`]).
pub fn write(path: &Path, payload: &str, platform: &Platform, source: (u64, u64)) -> Result<()> {
    let tables = tables(payload, platform, source)?;
    crate::store::write_parts_atomic(path, &[&tables, payload.as_bytes()])
}

/// The bytes of the index file up to the payload, which is the rest of it.
fn tables(payload: &str, platform: &Platform, source: (u64, u64)) -> Result<Vec<u8>> {
    let parsed: Payload<'_> =
        serde_json::from_str(payload).context("parse the Homebrew API payload")?;

    let formula_names: Vec<&str> = parsed.formulae.keys().map(|name| name.as_ref()).collect();
    let name_to_id: HashMap<&str, u32> = formula_names
        .iter()
        .enumerate()
        .map(|(id, name)| (*name, id as u32))
        .collect();

    // Parse each record's small fields in parallel; this is most of the cost.
    use rayon::prelude::*;
    let records: Vec<(&str, &RawValue)> = parsed
        .formulae
        .iter()
        .map(|(name, raw)| (name.as_ref(), *raw))
        .collect();
    let lites: Vec<(FormulaLite<'_>, u32)> = records
        .par_iter()
        .map(|(_, raw)| {
            // What a query would else read the whole record for.
            let flags = [
                ("\"oldnames\"", formula_flags::HAS_OLD_NAMES),
                ("\"service_", formula_flags::HAS_SERVICE),
                ("\":linux\"", formula_flags::MENTIONS_LINUX),
                ("\":macos\"", formula_flags::MENTIONS_MACOS),
            ]
            .into_iter()
            .filter(|(text, _)| raw.get().contains(text))
            .fold(0, |flags, (_, flag)| flags | flag);
            (serde_json::from_str(raw.get()).unwrap_or_default(), flags)
        })
        .collect();
    let cask_records: Vec<(&str, &RawValue)> = parsed
        .casks
        .iter()
        .map(|(token, raw)| (token.as_ref(), *raw))
        .collect();
    let cask_lites: Vec<CaskLite<'_>> = cask_records
        .par_iter()
        .map(|(_, raw)| serde_json::from_str(raw.get()).unwrap_or_default())
        .collect();

    let mut builder = Builder {
        strings: Vec::with_capacity(2 << 20),
        string_ids: HashMap::new(),
        text: Vec::with_capacity(1 << 20),
    };
    let mut formulae = Vec::with_capacity(records.len() * FORMULA_STRIDE);
    let mut deps = Vec::new();
    let mut dep_count = 0u32;

    for ((name, raw), (lite, mentions)) in records.iter().zip(&lites) {
        let (name_off, name_len) = builder.intern(name);
        let (desc_off, desc_len) = builder.text(lite.desc.as_deref().unwrap_or(""));
        let (ver_off, ver_len) = builder.intern(lite.stable_version.as_deref().unwrap_or(""));
        let deps_start = dep_count;
        let mut push_dep = |builder: &mut Builder, dep_name: &str, tags: u8| {
            let (off, len) = builder.intern(dep_name);
            push_u32(&mut deps, off);
            push_u32(&mut deps, len);
            push_u32(
                &mut deps,
                name_to_id.get(dep_name).copied().unwrap_or(u32::MAX),
            );
            push_u32(&mut deps, u32::from(tags));
            dep_count += 1;
        };
        for value in &lite.stable_dependencies {
            if let Some(dep) = api::parse_dependency(value)
                && !dep.name.starts_with(':')
            {
                push_dep(&mut builder, &dep.name, dep.tags.0);
            }
        }
        for value in &lite.stable_uses_from_macos {
            if let Some((dep_name, tags, since)) = api::parse_uses_from_macos(value)
                && uses_from_macos_needed(platform, since.as_deref())
            {
                push_dep(&mut builder, &dep_name, tags.0 | DepTags::USES_FROM_MACOS);
            }
        }
        let mut flags = *mentions;
        if lite.bottle_checksum.is_some() {
            flags |= formula_flags::HAS_BOTTLE;
        }
        let record = FormulaRecord {
            keg_only_args: lite.keg_only_args.clone(),
            ..FormulaRecord::default()
        };
        if record.is_keg_only_on(platform) {
            flags |= formula_flags::KEG_ONLY;
        }
        let (deprecated, disabled) =
            api::lifecycle(lite.deprecate_args.as_ref(), lite.disable_args.as_ref());
        if disabled {
            flags |= formula_flags::DISABLED;
        } else if deprecated {
            flags |= formula_flags::DEPRECATED;
        }
        let json = raw.get();
        for value in [
            name_off,
            name_len,
            desc_off,
            desc_len,
            ver_off,
            ver_len,
            lite.revision,
            lite.version_scheme,
            offset_of(payload, json),
            json.len() as u32,
            deps_start,
            dep_count - deps_start,
            flags,
            lite.bottle_rebuild,
        ] {
            push_u32(&mut formulae, value);
        }
    }

    let mut casks = Vec::with_capacity(cask_records.len() * CASK_STRIDE);
    for ((token, raw), lite) in cask_records.iter().zip(&cask_lites) {
        let (token_off, token_len) = builder.intern(token);
        let display = lite.names.first().map(|name| name.as_ref()).unwrap_or("");
        let (name_off, name_len) = builder.intern(display);
        let (desc_off, desc_len) = builder.text(lite.desc.as_deref().unwrap_or(""));
        let version = lite.version.as_deref().unwrap_or("latest");
        let (ver_off, ver_len) = builder.intern(version);
        let mut flags = 0;
        if lite.auto_updates == Some(true) {
            flags |= cask_flags::AUTO_UPDATES;
        }
        if version == "latest" {
            flags |= cask_flags::VERSION_LATEST;
        }
        let (deprecated, disabled) =
            api::lifecycle(lite.deprecate_args.as_ref(), lite.disable_args.as_ref());
        if disabled {
            flags |= cask_flags::DISABLED;
        } else if deprecated {
            flags |= cask_flags::DEPRECATED;
        }
        let json = raw.get();
        for value in [
            token_off,
            token_len,
            name_off,
            name_len,
            desc_off,
            desc_len,
            ver_off,
            ver_len,
            offset_of(payload, json),
            json.len() as u32,
            flags,
        ] {
            push_u32(&mut casks, value);
        }
    }

    let mut pairs = |map: &BTreeMap<Cow<'_, str>, Cow<'_, str>>| {
        let mut table = Vec::with_capacity(map.len() * PAIR_STRIDE);
        // BTreeMap iterates in sorted key order, which the lookups rely on.
        for (key, value) in map {
            let (key_off, key_len) = builder.intern(key);
            let (value_off, value_len) = builder.intern(value);
            for word in [key_off, key_len, value_off, value_len] {
                push_u32(&mut table, word);
            }
        }
        table
    };
    let aliases = pairs(&parsed.formula_aliases);
    let formula_renames = pairs(&parsed.formula_renames);
    let cask_renames = pairs(&parsed.cask_renames);
    let formula_migrations = pairs(&parsed.formula_tap_migrations);
    let cask_migrations = pairs(&parsed.cask_tap_migrations);

    let payload_meta = parsed.metadata.unwrap_or_default();
    let meta = serde_json::to_vec(&IndexMeta {
        bottle_tag: payload_meta.bottle_tag,
        generated_at: payload_meta.generated_at,
        homebrew_version: payload_meta.homebrew_version,
        formula_tap_git_head: parsed.formula_tap_git_head.unwrap_or_default(),
        cask_tap_git_head: parsed.cask_tap_git_head.unwrap_or_default(),
    })?;

    let parts: [&[u8]; SECTION_COUNT] = [
        &builder.strings,
        &formulae,
        &deps,
        &casks,
        &aliases,
        &formula_renames,
        &cask_renames,
        &formula_migrations,
        &cask_migrations,
        &builder.text,
        &meta,
        payload.as_bytes(),
    ];
    let [tables @ .., _] = parts;
    let total: usize = HEADER_LEN + tables.iter().map(|part| part.len()).sum::<usize>();
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&source.0.to_le_bytes());
    out.extend_from_slice(&source.1.to_le_bytes());
    let mut offset = HEADER_LEN as u64;
    for part in &parts {
        out.extend_from_slice(&offset.to_le_bytes());
        out.extend_from_slice(&(part.len() as u64).to_le_bytes());
        offset += part.len() as u64;
    }
    for table in tables {
        out.extend_from_slice(table);
    }
    Ok(out)
}

impl Index {
    /// Every `(alias, formula name)` pair of the alias table, sorted by alias.
    pub fn formula_alias_pairs(&self) -> impl Iterator<Item = (&str, &str)> + '_ {
        let table = self.section(Section::Aliases);
        (0..table.len() / PAIR_STRIDE).map(move |slot| {
            let at = slot * PAIR_STRIDE;
            (
                self.string(u32_at(table, at), u32_at(table, at + 4)),
                self.string(u32_at(table, at + 8), u32_at(table, at + 12)),
            )
        })
    }

    /// Every `(old token, new token)` pair of the cask rename table.
    pub fn cask_rename_pairs(&self) -> impl Iterator<Item = (&str, &str)> + '_ {
        let table = self.section(Section::CaskRenames);
        (0..table.len() / PAIR_STRIDE).map(move |slot| {
            let at = slot * PAIR_STRIDE;
            (
                self.string(u32_at(table, at), u32_at(table, at + 4)),
                self.string(u32_at(table, at + 8), u32_at(table, at + 12)),
            )
        })
    }

    /// Every `(formula name, tap)` pair of the formula tap migration table.
    pub fn formula_migration_pairs(&self) -> impl Iterator<Item = (&str, &str)> + '_ {
        let table = self.section(Section::FormulaMigrations);
        (0..table.len() / PAIR_STRIDE).map(move |slot| {
            let at = slot * PAIR_STRIDE;
            (
                self.string(u32_at(table, at), u32_at(table, at + 4)),
                self.string(u32_at(table, at + 8), u32_at(table, at + 12)),
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Arch, Os};

    const PAYLOAD: &str = r#"{"metadata":{"homebrew_version":"7.0.0","bottle_tag":"arm64_sequoia","generated_at":1},
"formulae":{"wget":{"desc":"Internet file retriever","stable_version":"1.25.0","revision":2,
"stable_dependencies":["openssl@3",{"pkgconf":":build"}],"bottle_checksum":"ab"},
"openssl@3":{"desc":"TLS","stable_version":"3.5.0","keg_only_args":[":versioned_formula"],
"stable_uses_from_macos":[["zlib"]]}},
"casks":{"firefox":{"names":["Firefox"],"desc":"Web browser","version":"162.0","auto_updates":true}},
"formula_aliases":{"openssl":"openssl@3"},"formula_renames":{"wget2-old":"wget"},
"cask_renames":{},"formula_tap_migrations":{},"cask_tap_migrations":{}}"#;

    fn open_built(platform: &Platform) -> (tempfile::TempDir, Index) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("index");
        write(&path, PAYLOAD, platform, (1, 2)).unwrap();
        let index = Index::open(&path).unwrap();
        (dir, index)
    }

    #[test]
    fn tables_answer_lookups_without_the_payload() {
        let mac = Platform {
            os: Os::Macos,
            arch: Arch::Arm64,
            macos_version: Some((15, 0)),
        };
        let (_dir, index) = open_built(&mac);
        let wget = index.resolve_formula("wget").unwrap();
        assert_eq!(index.formula_pkg_version(wget), "1.25.0_2");
        assert_eq!(index.formula_desc(wget), "Internet file retriever");
        let deps: Vec<_> = index
            .formula_deps(wget)
            .map(|edge| (edge.name, edge.tags.is_runtime()))
            .collect();
        assert_eq!(deps, [("openssl@3", true), ("pkgconf", false)]);
        assert_eq!(
            index.resolve_formula("openssl"),
            index.formula_id("openssl@3")
        );
        assert_eq!(index.resolve_formula("wget2-old"), Some(wget));
        assert_eq!(index.resolve_formula("homebrew/core/WGET"), Some(wget));
        assert!(index.formula_flags(wget) & formula_flags::HAS_BOTTLE != 0);
        let record = index.formula_record(wget).unwrap();
        assert_eq!(record.revision, 2);
        let firefox = index.resolve_cask("firefox").unwrap();
        assert_eq!(index.cask_name(firefox), "Firefox");
        assert_eq!(index.cask_record(firefox).unwrap().version(), "162.0");
        assert_eq!(index.meta.bottle_tag, "arm64_sequoia");
        // macOS provides zlib, so it is not a dependency there.
        let openssl = index.formula_id("openssl@3").unwrap();
        assert_eq!(index.formula_deps(openssl).count(), 0);
    }

    #[test]
    fn linux_adds_uses_from_macos_dependencies() {
        let linux = Platform {
            os: Os::Linux,
            arch: Arch::X86_64,
            macos_version: None,
        };
        let (_dir, index) = open_built(&linux);
        let openssl = index.formula_id("openssl@3").unwrap();
        let names: Vec<_> = index.formula_deps(openssl).map(|edge| edge.name).collect();
        assert_eq!(names, ["zlib"]);
    }
}
