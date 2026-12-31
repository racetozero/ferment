//! The checked path accepts only a compact tree it can reproduce exactly.
//! Preserve the original bytes of the tab outside the version strings.
use super::{Plan, Result, Value, advances, read_file};
use anyhow::{Context as _, ensure};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Clone, PartialEq)]
struct Attributes {
    mode: u32,
    group: u32,
    #[cfg(target_os = "macos")]
    flags: u32,
    extra: BTreeMap<std::ffi::OsString, Vec<u8>>,
}

#[derive(Clone, PartialEq)]
enum Entry {
    Directory(Attributes),
    File(Attributes, Vec<u8>),
    Link(Attributes, PathBuf),
}

#[derive(PartialEq)]
pub(super) struct Tree(BTreeMap<PathBuf, Entry>);

#[derive(Deserialize)]
struct Receipt<'a> {
    #[serde(borrow)]
    source: Source<'a>,
    loaded_from_internal_api: bool,
    uninstall_flight_blocks: bool,
    uninstall_artifacts: Value,
}

#[derive(Deserialize)]
struct Source<'a> {
    tap: &'a str,
    version: &'a str,
    bundle_short_version: Option<&'a str>,
    bundle_version: Option<&'a str>,
}

impl Plan {
    // A plain app record includes the staged symlink. For an installer
    // only the metadata tree moves. No installer payload is ever copied.
    fn metadata(&self) -> &Path {
        Path::new(if self.pkg.is_some() { "" } else { ".metadata" })
    }

    fn version_roots(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(Path::new("")).chain(self.pkg.is_none().then(|| self.metadata()))
    }
}

impl Tree {
    pub(super) fn read(root: &Path) -> Result<Self> {
        fn visit(tree: &mut Tree, root: &Path, name: &Path) -> Result<()> {
            ensure!(
                tree.0.len() < 16 && name.components().count() <= 6,
                "unsupported receipt layout"
            );
            let path = if name.as_os_str().is_empty() {
                root.to_owned()
            } else {
                root.join(name)
            };
            let meta = path.symlink_metadata()?;
            ensure!(
                meta.uid() == rustix::process::geteuid().as_raw(),
                "foreign receipt entry"
            );
            let mode = meta.mode() & 0o7777;
            let mut extra = BTreeMap::new();
            for key in xattr::list(&path)? {
                // macOS assigns provenance to the new inode itself.
                if key != "com.apple.provenance" {
                    let bytes =
                        xattr::get(&path, &key)?.context("attribute changed during read")?;
                    extra.insert(key, bytes);
                }
            }
            let attrs = Attributes {
                mode,
                group: meta.gid(),
                extra,
                #[cfg(target_os = "macos")]
                flags: std::os::macos::fs::MetadataExt::st_flags(&meta),
            };
            let entry = if meta.is_dir() {
                ensure!(mode & 0o700 == 0o700, "inaccessible receipt directory");
                Entry::Directory(attrs)
            } else if meta.is_symlink() && meta.nlink() == 1 {
                Entry::Link(attrs, fs::read_link(&path)?)
            } else {
                ensure!(meta.is_file(), "unexpected receipt entry");
                Entry::File(attrs, read_file(&path, 1 << 20)?)
            };
            tree.0.insert(name.to_owned(), entry);
            if meta.is_dir() {
                for child in fs::read_dir(path)? {
                    visit(tree, root, &name.join(child?.file_name()))?;
                }
            }
            Ok(())
        }
        let mut tree = Tree(BTreeMap::new());
        visit(&mut tree, root, Path::new(""))?;
        Ok(tree)
    }

    // Copy only the validated compact tree. Archive mode preserves ACLs,
    // extended attributes and modes without following the staged symlink.
    pub(super) fn stage(
        &self,
        source: &Path,
        ready: &Path,
        plan: &Plan,
        after: &Tree,
    ) -> Result<()> {
        let copied = Command::new("/bin/cp")
            .env_clear()
            .arg("-a")
            .arg(source)
            .arg(ready)
            .output()?;
        ensure!(
            copied.status.success() && Self::read(ready)? == *self,
            "receipt changed during copy"
        );
        for base in plan.version_roots() {
            let dir = ready.join(base);
            fs::rename(dir.join(&plan.from), dir.join(&plan.version))?;
        }
        let tab = plan.metadata().join("INSTALL_RECEIPT.json");
        let mut file = fs::File::options()
            .write(true)
            .custom_flags(super::NO_LINKS | libc::O_NONBLOCK)
            .open(ready.join(&tab))?;
        let metadata = file.metadata()?;
        ensure!(
            metadata.is_file() && metadata.nlink() == 1,
            "unexpected staged receipt"
        );
        file.set_len(0)?;
        file.write_all(after.file(&tab)?)?;
        file.sync_all()?;
        Ok(())
    }

    fn file(&self, name: &Path) -> Result<&[u8]> {
        match self.0.get(name) {
            Some(Entry::File(_, data)) => Ok(data),
            _ => anyhow::bail!("missing receipt file"),
        }
    }

    pub(super) fn updated(&self, plan: &Plan, actions: &Value) -> Result<Option<Self>> {
        let metadata = plan.metadata().to_owned();
        let tab = metadata.join("INSTALL_RECEIPT.json");
        let data = self.file(&tab)?;
        let receipt: Receipt<'_> = serde_json::from_slice(data).context("invalid receipt")?;
        let source = receipt.source;
        let old = source.version;
        let current = old == plan.version;
        let parsed: Value = serde_json::from_slice(data)?;
        ensure!(
            parsed.pointer("/source/version").and_then(Value::as_str) == Some(old)
                && receipt.loaded_from_internal_api
                && !receipt.uninstall_flight_blocks
                && source.tap == "homebrew/cask"
                && (old == plan.from || current)
                && &receipt.uninstall_artifacts == actions,
            "receipt or uninstall instructions differ"
        );

        let folder = metadata.join(old);
        let stamp = self
            .0
            .keys()
            .find(|p| p.parent() == Some(&folder))
            .context("missing receipt timestamp")?;
        let text = stamp
            .file_name()
            .and_then(|s| s.to_str())
            .context("invalid timestamp")?;
        let (date, fraction) = text.split_once('.').unwrap_or((text, "0"));
        ensure!(
            date.len() == 14
                && !fraction.is_empty()
                && date
                    .bytes()
                    .chain(fraction.bytes())
                    .all(|b| b.is_ascii_digit()),
            "invalid receipt timestamp"
        );
        let casks = stamp.join("Casks");
        let marker = casks.join(format!("{}.json", plan.token));
        ensure!(
            serde_json::from_slice::<Value>(self.file(&marker)?)? == serde_json::json!({}),
            "noncompact caskfile"
        );
        let mut expected = BTreeSet::from([
            PathBuf::new(),
            metadata.clone(),
            tab.clone(),
            folder.clone(),
            stamp.clone(),
            casks,
            marker,
        ]);
        let config = metadata.join("config.json");
        if self.0.contains_key(&config) {
            let settings: serde_json::Map<String, Value> =
                serde_json::from_slice(self.file(&config)?)?;
            for key in ["default", "env", "explicit"] {
                if let Some(section) = settings.get(key) {
                    ensure!(
                        section.is_object()
                            && section.get("appdir").is_none_or(|s| s == "/Applications"),
                        "custom application directory"
                    );
                }
            }
            expected.insert(config);
        }
        if plan.pkg.is_none() {
            let link = Path::new(old).join(&plan.app);
            ensure!(
                matches!(self.0.get(&link), Some(Entry::Link(_,path)) if path.as_os_str() == plan.app_path().as_os_str()),
                "unexpected staged link"
            );
            expected.insert(PathBuf::from(old));
            expected.insert(link);
        }
        ensure!(
            expected.iter().eq(self.0.keys()),
            "unrecognized receipt entries"
        );

        // The borrowed strings identify exact byte ranges, including when
        // unknown fields elsewhere happen to have the same value.
        let mut edits = vec![(old, plan.version.as_str())];
        match (source.bundle_short_version, source.bundle_version) {
            (None, None) => {
                ensure!(
                    parsed["source"].get("bundle_short_version").is_none()
                        && parsed["source"].get("bundle_version").is_none(),
                    "null bundle version"
                );
            }
            (Some(short), Some(build))
                if plan.pkg.is_none()
                    && short == old
                    && (if current {
                        build == plan.build
                    } else {
                        advances(build, &plan.build)
                    }) =>
            {
                edits.push((short, &plan.version));
                edits.push((build, &plan.build));
            }
            _ => anyhow::bail!("inconsistent bundle version"),
        }
        if current {
            return Ok(None);
        }
        let mut bytes = data.to_vec();
        edits.sort_by_key(|(s, _)| std::cmp::Reverse(s.as_ptr()));
        for (value, replacement) in edits {
            let start = value.as_ptr() as usize - data.as_ptr() as usize;
            bytes.splice(start..start + value.len(), replacement.bytes());
        }
        let mut updated = BTreeMap::new();
        for (name, entry) in &self.0 {
            let mut entry = entry.clone();
            if name == &tab
                && let Entry::File(_, data) = &mut entry
            {
                *data = bytes.clone();
            }
            let mut next = name.clone();
            for base in plan.version_roots() {
                let prefix = base.join(old);
                if let Ok(suffix) = name.strip_prefix(&prefix) {
                    next = prefix.with_file_name(&plan.version);
                    if !suffix.as_os_str().is_empty() {
                        next.push(suffix);
                    }
                }
            }
            updated.insert(next, entry);
        }
        Ok(Some(Tree(updated)))
    }
}
