//! Record a single app's self-update without downloading or running artifacts.

use super::artifacts::Env;
use super::installer::{Meta, OutdatedCask, Prepared};
use super::record::Artifact;
use super::{CaskOptions, state};
use crate::config::Config;
use crate::index::Index;
use crate::outdated::{self, AppStatus};
use crate::tap::{self, TapName};
use anyhow::{Context as _, Result, bail, ensure};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};

mod verified;
pub use verified::verified;

fn symlinked(a: &Artifact) -> bool {
    matches!(
        a.key.as_str(),
        "binary"
            | "command_wrapper"
            | "manpage"
            | "bash_completion"
            | "zsh_completion"
            | "fish_completion"
            | "pwsh_completion"
    )
}

impl Env<'_> {
    // Unlike receipt entries, a full installed definition also records
    // the absolute target alongside each moved or linked action.
    fn installed_entry(&self, a: &Artifact) -> Result<Value> {
        let mut entry = a.to_receipt();
        if super::record::moved_kind(&a.key).is_some() {
            entry["target"] = json!(self.moved_target(a)?);
        } else if symlinked(a) {
            entry["target"] = json!(self.link_paths(a)?.1);
        }
        Ok(entry)
    }
}

impl Prepared {
    /// Keep the installed definition compact. When the receipt omits
    /// install-only actions (e.g. pkg), save them for the next comparison.
    pub(super) fn installed_json(&self, env: &Env<'_>) -> Result<Value> {
        let mut saved = json!({});
        if self.record.auto_updates == Some(true)
            && self.version() != "latest"
            && outdated::single_app(&self.artifacts, &self.config.dir("appdir")).is_some()
            && self.artifacts.iter().any(|a| !a.has_uninstall_phase())
        {
            saved["artifacts"] = self
                .artifacts
                .iter()
                .map(|a| env.installed_entry(a))
                .collect::<Result<Value>>()?;
        }
        Ok(saved)
    }
}

/// Compare a multiset, including duplicates. Uninstall-only instructions
/// may change. Never reconstruct missing install actions from today's index.
fn equivalent(entries: &Value, expected: &[Value]) -> bool {
    let Some(entries) = entries.as_array() else {
        return false;
    };
    let install = |v: &&Value| {
        ![
            "uninstall",
            "zap",
            "uninstall_preflight_steps",
            "uninstall_postflight_steps",
        ]
        .iter()
        .any(|k| {
            v.as_object().is_some_and(|m| m.len() == 1) && v.get(k).is_some_and(Value::is_array)
        })
    };
    let mut remaining: Vec<_> = expected.iter().filter(install).collect();
    for entry in entries.iter().filter(install) {
        let Some(i) = remaining.iter().position(|a| *a == entry) else {
            return false;
        };
        remaining.swap_remove(i);
    }
    remaining.is_empty()
}

fn matches_install(saved: &Value, tab: &Value, prepared: &Prepared, env: &Env<'_>) -> Result<bool> {
    if !saved
        .as_object()
        .is_some_and(|m| m.keys().all(|k| k == "artifacts"))
        || prepared.url_kwargs.contains_key("only_path")
        || prepared.has_ruby_blocks()
        || prepared.artifacts.len() != prepared.record.raw_artifacts.len()
        || tab
            .get("uninstall_flight_blocks")
            .is_some_and(|v| v != false)
    {
        return Ok(false);
    }
    let artifacts = &prepared.artifacts;
    let receipt = state::uninstall_artifacts(artifacts);
    if !equivalent(&tab["uninstall_artifacts"], &receipt) {
        return Ok(false);
    }
    match saved.get("artifacts") {
        Some(full) => {
            let entries = artifacts
                .iter()
                .map(|a| env.installed_entry(a))
                .collect::<Result<Vec<_>>>()?;
            Ok(equivalent(full, &entries))
        }
        None => Ok(artifacts.iter().all(Artifact::has_uninstall_phase)),
    }
}

struct Link {
    target: PathBuf,
    old: PathBuf,
    new: PathBuf,
}

fn links(env: &Env<'_>, prepared: &Prepared, next: &Path) -> Result<Option<Vec<Link>>> {
    let mut links: Vec<Link> = Vec::new();
    for artifact in &prepared.artifacts {
        // Wrappers and scripts can embed the stage path or add other links.
        if matches!(
            artifact.key.as_str(),
            "command_wrapper" | "generated_script" | "preflight_steps" | "postflight_steps"
        ) {
            return Ok(None);
        }
        if !symlinked(artifact) {
            continue;
        }
        let (source, target, _) = env.link_paths(artifact)?;
        let Ok(relative) = source.strip_prefix(&env.staged) else {
            continue;
        };
        let Some(parent) = target.parent() else {
            return Ok(None);
        };
        match fs::symlink_metadata(&target) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Ok(m) if !m.is_symlink() => continue,
            Err(e) => return Err(e.into()),
            _ => {}
        }
        let old = fs::read_link(&target)?;
        let actual = crate::link::normalize(&parent.join(&old));
        let Ok(resolved) = target.canonicalize() else {
            return Ok(None);
        };
        // A replacement link belongs to the user. If it might depend
        // on the staged version, keep the entire installation unchanged.
        if actual != source {
            if actual.starts_with(&env.staged)
                || resolved.starts_with(env.staged.canonicalize()?)
                || source.canonicalize().is_ok_and(|p| p == resolved)
            {
                return Ok(None);
            }
            continue;
        }
        let prefix = &env.paths.prefix;
        let Ok(subdir) = parent.strip_prefix(prefix) else {
            return Ok(None);
        };
        if subdir
            .components()
            .any(|c| !matches!(c, std::path::Component::Normal(_)))
            || parent.canonicalize()? != prefix.canonicalize()?.join(subdir)
            || target.starts_with(&env.paths.caskroom)
            || links.iter().any(|link| link.target == target)
            || source.canonicalize().as_ref().ok() != Some(&resolved)
        {
            return Ok(None);
        }
        let new = next.join(relative);
        let new = if old.is_absolute() {
            new
        } else {
            crate::link::relative_path(parent, &new)
        };
        links.push(Link { target, old, new });
    }
    Ok(Some(links))
}

/// Only replace the compact metadata layout we can reproduce in full.
/// No descent into arbitrary directories and no copying of staged payloads.
#[derive(PartialEq)]
struct Installed {
    stamp: std::ffi::OsString,
    receipt: Value,
    caskfile: Value,
    config: Option<Value>,
}

fn directory(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

fn absent(p: &Path) -> bool {
    fs::symlink_metadata(p).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

impl Installed {
    fn read(metadata: &Path, token: &str, version: &str) -> Option<Self> {
        use std::os::unix::fs::MetadataExt as _;
        let user = rustix::process::geteuid().as_raw();
        // The replaced tree must be removable without changing permissions.
        let writable = |dir: &Path| {
            fs::symlink_metadata(dir)
                .is_ok_and(|m| m.is_dir() && m.uid() == user && m.mode() & 0o300 == 0o300)
        };
        let read = |p: &Path| {
            let m = fs::symlink_metadata(p).ok()?;
            (m.is_file() && m.uid() == user)
                .then(|| state::read_json(p))?
                .filter(Value::is_object)
        };
        let only = |dir: &Path| {
            if !writable(dir) {
                return None;
            }
            let mut entries = fs::read_dir(dir).ok()?;
            let one = entries.next()?.ok()?;
            entries.next().is_none().then_some(one)
        };
        if !writable(metadata) {
            return None;
        }
        let receipt = read(&metadata.join("INSTALL_RECEIPT.json"))?;
        let settings = metadata.join("config.json");
        let config = if absent(&settings) {
            None
        } else {
            Some(read(&settings)?)
        };
        let count = 2 + usize::from(config.is_some());
        if fs::read_dir(metadata).ok()?.count() != count {
            return None;
        }
        let stamp = only(&metadata.join(version))?;
        let casks = only(&stamp.path())?;
        if casks.file_name() != "Casks" {
            return None;
        }
        let file = only(&casks.path())?;
        if file.file_name() != std::ffi::OsStr::new(&format!("{token}.json")) {
            return None;
        }
        Some(Self {
            stamp: stamp.file_name(),
            receipt,
            caskfile: read(&file.path())?,
            config,
        })
    }

    fn prepare(
        &self,
        metadata: &Path,
        ready: &Path,
        item: &OutdatedCask,
        tab: &Value,
        saved: &Value,
    ) -> Result<()> {
        let old = metadata.join(&item.installed);
        let new = ready.join(&item.current);
        let old_stamp = old.join(&self.stamp);
        let new_stamp = new.join(&self.stamp);
        let old_casks = old_stamp.join("Casks");
        let new_casks = new_stamp.join("Casks");
        fs::create_dir_all(&new_casks)?;
        let file = format!("{}.json", item.token);
        state::write_json(&new_casks.join(&file), saved, false)?;
        state::write_json(&ready.join("INSTALL_RECEIPT.json"), tab, true)?;
        if self.config.is_some() {
            fs::hard_link(metadata.join("config.json"), ready.join("config.json"))?;
        }
        for (from, to) in [
            (old_casks.join(file.as_str()), new_casks.join(file)),
            (
                metadata.join("INSTALL_RECEIPT.json"),
                ready.join("INSTALL_RECEIPT.json"),
            ),
            (old_casks, new_casks),
            (old_stamp, new_stamp),
            (old, new),
            (metadata.to_owned(), ready.to_owned()),
        ] {
            fs::set_permissions(to, fs::symlink_metadata(from)?.permissions())?;
        }
        Ok(())
    }
}

fn exchange(from: &Path, to: &Path) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, from, CWD, to, RenameFlags::EXCHANGE)
        .with_context(|| format!("exchange {} and {}", from.display(), to.display()))
}

fn identity(path: &Path) -> Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;
    let m = fs::symlink_metadata(path)?;
    Ok((m.dev(), m.ino()))
}

/// While the live stage is still called 'old', 'new' points to it. Links
/// can move one by one and the metadata can change in one exchange. Both
/// names work until we exchange the stage with the bridge as the last step.
/// Neither a download nor a copy of the staged files is needed.
fn publish(
    scratch: tempfile::TempDir,
    root: &Path,
    item: &OutdatedCask,
    installed: &Installed,
    links: &[Link],
    verify: impl FnOnce() -> Result<()>,
    mut swap: impl FnMut(&Path, &Path) -> Result<()>,
) -> Result<()> {
    let old = root.join(&item.installed);
    let new = root.join(&item.current);
    let ready = scratch.path().join("ready");
    let prepared = Installed::read(&ready, &item.token, &item.current)
        .context("invalid staged cask metadata")?;
    let mut pairs = Vec::new();
    for (i, link) in links.iter().enumerate() {
        let path = scratch.path().join(i.to_string());
        symlink(&link.new, &path)?;
        pairs.push((path, link.target.clone()));
    }
    pairs.push((ready.clone(), root.join(".metadata")));
    let bridge = scratch.path().join("bridge");
    symlink(&item.installed, &bridge)?;
    let bridge_id = identity(&bridge)?;
    let stage_id = identity(&old)?;
    let mut ids = pairs
        .iter()
        .map(|(a, b)| Ok((identity(a)?, identity(b)?)))
        .collect::<Result<Vec<_>>>()?;
    pairs.push((old.clone(), new.clone()));
    ids.push((stage_id, bridge_id));
    for link in links {
        ensure!(
            fs::read_link(&link.target)? == link.old,
            "link changed during refresh"
        );
    }

    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, &bridge, CWD, &new, RenameFlags::NOREPLACE)?;
    let mut done = 0;
    let result = (|| -> Result<()> {
        for ((a, b), &(first, second)) in pairs.iter().zip(&ids) {
            ensure!(
                identity(a)? == first && identity(b)? == second,
                "cask changed during refresh"
            );
            swap(a, b)?;
            done += 1;
            ensure!(
                identity(a)? == second && identity(b)? == first,
                "cask changed during exchange"
            );
        }
        ensure!(
            Installed::read(&ready, &item.token, &item.installed).as_ref() == Some(installed),
            "metadata changed during refresh"
        );
        for (i, link) in links.iter().enumerate() {
            ensure!(
                fs::read_link(&pairs[i].0)? == link.old,
                "link replaced during refresh"
            );
            ensure!(
                link.target.exists(),
                "broken link after refresh: {}",
                link.target.display()
            );
        }
        // Keep the old state until the caller has rechecked the app.
        verify()?;
        ensure!(
            Installed::read(&ready, &item.token, &item.installed).as_ref() == Some(installed),
            "backup metadata changed during verification"
        );
        ensure!(
            Installed::read(&root.join(".metadata"), &item.token, &item.current).as_ref()
                == Some(&prepared),
            "published metadata changed during refresh"
        );
        Ok(())
    })();
    let cleanup = (|| -> Result<()> {
        if result.is_err() {
            for ((a, b), &(first, second)) in pairs.iter().zip(&ids).take(done).rev() {
                ensure!(identity(b)? == first, "replacement changed during rollback");
                swap(a, b)?;
                ensure!(
                    identity(a)? == first && identity(b)? == second,
                    "cask changed during rollback"
                );
            }
        }
        let alias = if result.is_ok() { &old } else { &new };
        ensure!(identity(alias)? == bridge_id, "temporary link replaced");
        renameat_with(CWD, alias, CWD, &bridge, RenameFlags::NOREPLACE)?;
        ensure!(
            identity(&bridge)? == bridge_id,
            "temporary link replaced during cleanup"
        );
        // A non-cooperating writer can have placed files in the newly
        // published metadata while we were rolling back. Keep those files.
        if result.is_err() {
            ensure!(
                Installed::read(&ready, &item.token, &item.current).as_ref() == Some(&prepared),
                "metadata changed during rollback"
            );
        }
        Ok(())
    })();
    if let Err(error) = cleanup {
        bail!(
            "could not finish cask refresh: {error:#}. Backup kept at {}",
            scratch.keep().display()
        );
    }
    scratch.close()?;
    result
}

/// `Current` compares receipt and catalog versions only. An ambiguous
/// installation is never evidence that an app is current.
pub enum Outcome {
    Refreshed { before: String, after: String },
    Current(String),
    Skipped(&'static str),
}

enum Request<'a> {
    Planned(&'a OutdatedCask),
    Named(Option<&'a TapName>),
}

/// Explicit receipt maintenance has no install plan to fall back to.
/// An installed tap can be used even when the API index is unavailable.
pub fn named(
    config: &Config,
    index: Option<&Index>,
    token: &str,
    tap: Option<&TapName>,
) -> Result<Outcome> {
    refresh(config, index, token, Request::Named(tap))
}

/// An upgrade must still match the original plan under the same cask lock.
pub fn self_update(config: &Config, index: &Index, item: &OutdatedCask) -> Result<bool> {
    Ok(matches!(
        refresh(config, Some(index), &item.token, Request::Planned(item))?,
        Outcome::Refreshed { .. }
    ))
}

fn valid_version(value: &str) -> bool {
    crate::cellar::check_package_name(value).is_ok()
        && value != "latest"
        && !value.ends_with(".upgrading")
}

// A second stage or an unfinished bridge can be left by an interrupted
// exchange, even when the receipt already matches the index.
fn sole_stage(root: &Path) -> Result<Option<String>> {
    let mut version = None;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if entry.file_name() == ".metadata" || kind.is_file() {
            continue;
        }
        if !kind.is_dir() || version.is_some() {
            return Ok(None);
        }
        let Some(name) = entry
            .file_name()
            .into_string()
            .ok()
            .filter(|v| valid_version(v))
        else {
            return Ok(None);
        };
        version = Some(name);
    }
    Ok(version)
}

struct Definition {
    prepared: Prepared,
    source_path: PathBuf,
    tap_git_head: Option<String>,
}

// Resolve the exact installed source. Do not follow renames or substitute a
// same-named API entry for a missing checkout.
fn definition(
    config: &Config,
    index: Option<&Index>,
    token: &str,
    tab: &Value,
    request: &Request<'_>,
    options: &CaskOptions,
) -> Result<Option<Definition>> {
    let Some(origin) = tab
        .pointer("/source/tap")
        .and_then(Value::as_str)
        .and_then(TapName::parse)
        .filter(|t| !t.repo.is_empty())
    else {
        return Ok(None);
    };
    let from_api = match request {
        Request::Planned(item) if item.install_name == token => {
            if origin.full() != "homebrew/cask" {
                return Ok(None);
            }
            true
        }
        Request::Planned(item) => {
            if !matches!(tap::split_full_name(&item.install_name), Some((tap, name)) if tap == origin && name == token)
            {
                return Ok(None);
            }
            false
        }
        Request::Named(tap) => {
            if tap.is_some_and(|t| t != &origin) {
                bail!("Cask {token} is installed from a different tap");
            }
            origin.full() == "homebrew/cask"
                && (tap.is_none() || std::env::var_os("HOMEBREW_NO_INSTALL_FROM_API").is_none())
        }
    };

    let paths = &config.paths;
    let (bytes, source_path, tap_git_head) = if from_api {
        let index = index.context("No matching cached package index. Run `fm update` first")?;
        let Some(id) = index.cask_id(token) else {
            return Ok(None);
        };
        let meta = Meta::from_index(config, index);
        (index.cask_json(id)?, meta.source_path, meta.tap_git_head)
    } else {
        let Some(path) = tap::find_cask_file(paths, &origin, token) else {
            return Ok(None);
        };
        (
            tap::local_cask_json(config, &origin, token, &path)?,
            path,
            tap::git_head(&origin.path(paths)),
        )
    };

    let prepared = Prepared::new(config, token, &bytes, options)?;
    let tap_name = prepared
        .record
        .tap_string
        .as_deref()
        .unwrap_or("homebrew/cask");
    if prepared.record.is_disabled()
        || prepared.record.auto_updates != Some(true)
        || TapName::parse(tap_name) != Some(origin)
        || !valid_version(prepared.version())
    {
        return Ok(None);
    }
    Ok(Some(Definition {
        prepared,
        source_path,
        tap_git_head,
    }))
}

fn refresh(
    config: &Config,
    index: Option<&Index>,
    token: &str,
    request: Request<'_>,
) -> Result<Outcome> {
    use Outcome::Skipped;
    use std::os::unix::fs::MetadataExt as _;

    let paths = &config.paths;
    crate::cellar::check_package_name(token)?;
    super::guard(&paths.caskroom)?;
    let root = paths.caskroom.join(token);
    let metadata = root.join(".metadata");
    if absent(&root) && matches!(request, Request::Named(_)) {
        bail!("Cask {token} is not installed");
    }
    let lock = crate::install::package_lock(config, token, "cask")?
        .context("cannot open the cask lock")?;
    let held = lock.metadata()?;
    let lock_path = paths.locks().join(format!("{token}.cask.lock"));
    if !directory(&root) || !directory(&metadata) {
        return Ok(Skipped("unrecognized installation"));
    }
    let pin = state::pin_path(paths, token);
    if !absent(&pin) {
        return Ok(Skipped("pinned or unreadable pin"));
    }
    let Some(old) = sole_stage(&root)? else {
        return Ok(Skipped("ambiguous staged version"));
    };
    if let Request::Planned(item) = request
        && item.installed != old
    {
        return Ok(Skipped("version changed"));
    }
    let Some(installed) = Installed::read(&metadata, token, &old) else {
        return Ok(Skipped("unrecognized metadata"));
    };
    let tab = &installed.receipt;
    if tab.pointer("/source/version").and_then(Value::as_str) != Some(old.as_str()) {
        return Ok(Skipped("inconsistent receipt version"));
    }
    // Use saved settings, including language, instead of new install options.
    let options = CaskOptions::default();
    let Some(Definition {
        prepared,
        source_path,
        tap_git_head,
    }) = definition(config, index, token, tab, &request, &options)?
    else {
        return Ok(Skipped("no matching local self-updating cask"));
    };
    let new = prepared.version().to_owned();
    if let Request::Planned(item) = request
        && item.current != new
    {
        return Ok(Skipped("version changed"));
    }
    let next = root.join(&new);
    if old != new && !absent(&next) {
        return Ok(Skipped("target version already exists"));
    }
    let item = OutdatedCask {
        token: token.to_owned(),
        install_name: token.to_owned(),
        installed: old,
        current: new,
    };
    let old = &item.installed;
    let new = &item.current;
    let staged = root.join(old);
    let env = Env {
        paths,
        token,
        version: old,
        staged,
        config: &prepared.config,
        options: &options,
        home: super::home(),
        auto_updates: true,
        temp: PathBuf::new(),
        skip_missing: false,
        upgrading: false,
    };
    if !matches_install(&installed.caskfile, tab, &prepared, &env)? {
        return Ok(Skipped("install actions differ"));
    }
    let Some(app) = prepared.artifacts.iter().find(|a| a.key == "app") else {
        return Ok(Skipped("no app artifact"));
    };
    let source_link = super::inside(&env.staged, app.source()?)?;
    let target = env.moved_target(app)?;
    let settings = installed
        .config
        .as_ref()
        .map(super::CaskConfig::from_json)
        .unwrap_or_default();
    if !source_link.is_symlink()
        || !directory(&target)
        || source_link
            .canonicalize()
            .ok()
            .is_none_or(|resolved| target.canonicalize().ok() != Some(resolved))
        || outdated::single_app(&prepared.artifacts, &settings.dir("appdir")).as_ref()
            != Some(&target)
    {
        return Ok(Skipped("unverified app link"));
    }
    let Some(links) = links(&env, &prepared, &next)? else {
        return Ok(Skipped("unverified linked artifact"));
    };
    // An independent updater does not take the cask lock. Check the app and
    // its staged link again before committing and while rollback is possible.
    let target_id = identity(&target)?;
    let link_id = identity(&source_link)?;
    let Some(versions) = outdated::bundle_versions(&target)
        .filter(|(short, build)| short.is_some() || build.is_some())
    else {
        return Ok(Skipped("no app version"));
    };
    if old == new {
        return Ok(Outcome::Current(item.installed));
    }
    if outdated::bundle_status(old, new, &versions, &outdated::recorded_versions(tab))
        != AppStatus::SelfUpdated
    {
        return Ok(Skipped("no confirmed self-update"));
    }

    let mut updated = tab.clone();
    let source = updated["source"]
        .as_object_mut()
        .context("invalid cask receipt")?;
    source.remove("bundle_short_version");
    source.remove("bundle_version");
    source.insert("version".into(), json!(new));
    source.insert("path".into(), json!(source_path));
    source.insert("tap_git_head".into(), json!(tap_git_head));
    updated["uninstall_artifacts"] = json!(state::uninstall_artifacts(&prepared.artifacts));
    updated["uninstall_flight_blocks"] = false.into();

    let _deferred = crate::interrupt::defer();
    let scratch = tempfile::Builder::new()
        .prefix(".refresh-")
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir_in(&paths.caskroom)?;
    installed.prepare(
        &metadata,
        &scratch.path().join("ready"),
        &item,
        &updated,
        &prepared.installed_json(&env)?,
    )?;
    let unchanged = |link: &Path| -> Result<bool> {
        Ok(absent(&pin)
            && identity(&lock_path)? == (held.dev(), held.ino())
            && identity(link)? == link_id
            && identity(&target)? == target_id
            && link.canonicalize()? == target.canonicalize()?
            && outdated::bundle_versions(&target).as_ref() == Some(&versions))
    };
    if Installed::read(&metadata, token, old).as_ref() != Some(&installed)
        || !unchanged(&source_link)?
    {
        return Ok(Skipped("installation changed during refresh"));
    }
    let published = super::inside(&next, app.source()?)?;
    publish(
        scratch,
        &root,
        &item,
        &installed,
        &links,
        || {
            ensure!(
                unchanged(&published)?,
                "installation changed during refresh"
            );
            Ok(())
        },
        exchange,
    )?;
    Ok(Outcome::Refreshed {
        before: item.installed,
        after: item.current,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // Fail each exchange in turn (two links, the metadata and the stage).
    // Zero injects a final verification failure after all four exchanges.
    // Reads at every boundary must still see a usable installation.
    #[test]
    fn failed_exchanges_restore_the_original_receipt_and_links() {
        for (fail_at, concurrent) in [
            (1, false),
            (2, false),
            (3, false),
            (4, false),
            (4, true),
            (0, false),
            (0, true),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().join("demo");
            let metadata = root.join(".metadata");
            let stage = root.join("1");
            let file = metadata.join("1/stamp/Casks/demo.json");
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::create_dir_all(&stage).unwrap();
            fs::write(file, "{}").unwrap();
            let receipt = metadata.join("INSTALL_RECEIPT.json");
            fs::write(&receipt, r#"{"v":1}"#).unwrap();
            let item = OutdatedCask {
                token: "demo".into(),
                install_name: "demo".into(),
                installed: "1".into(),
                current: "2".into(),
            };
            let installed = Installed::read(&metadata, &item.token, &item.installed).unwrap();
            let scratch = tempfile::tempdir_in(temp.path()).unwrap();
            installed
                .prepare(
                    &metadata,
                    &scratch.path().join("ready"),
                    &item,
                    &json!({"v":2}),
                    &json!({}),
                )
                .unwrap();
            let links = ["a", "b"].map(|name| {
                fs::write(stage.join(name), name).unwrap();
                let target = temp.path().join(name);
                let old = Path::new("demo/1").join(name);
                symlink(&old, &target).unwrap();
                Link {
                    target,
                    old,
                    new: root.join("2").join(name),
                }
            });
            let backup = scratch.path().join("ready/keep");
            let mut calls = 0;
            let result = publish(
                scratch,
                &root,
                &item,
                &installed,
                &links,
                || {
                    assert_eq!(fail_at, 0);
                    assert_eq!(state::read_json(&receipt).unwrap()["v"], 2);
                    if concurrent {
                        fs::write(metadata.join("keep"), "other writer")?;
                        return Ok(());
                    }
                    bail!("injected failure after publication")
                },
                |a, b| {
                    calls += 1;
                    for link in &links {
                        assert!(link.target.is_file());
                    }
                    let version = state::read_json(&receipt).unwrap()["v"].to_string();
                    assert!(root.join(version).join("a").is_file());
                    if calls == fail_at {
                        if concurrent {
                            fs::write(metadata.join("keep"), "other writer").unwrap();
                        }
                        bail!("injected failure")
                    }
                    exchange(a, b)
                },
            );
            let error = result.unwrap_err().to_string();
            if concurrent {
                assert_eq!(fs::read_to_string(&backup).unwrap(), "other writer");
                assert!(error.contains("Backup kept"), "{error}");
            } else {
                assert!(error.contains("injected failure"));
            }
            assert_eq!(calls, if fail_at == 0 { 8 } else { 2 * fail_at - 1 });
            assert_eq!(fs::read_to_string(receipt).unwrap(), r#"{"v":1}"#);
            assert!(stage.is_dir() && !stage.is_symlink());
            assert!(absent(&root.join("2")));
            for link in links {
                assert_eq!(fs::read_link(link.target).unwrap(), link.old);
            }
            assert_eq!(
                fs::read_dir(temp.path()).unwrap().count(),
                3 + usize::from(concurrent)
            );
        }
    }
}
