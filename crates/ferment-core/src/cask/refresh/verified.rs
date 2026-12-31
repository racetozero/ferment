//! Caller-pinned refreshes have a smaller, closed set of accepted layouts.
//! Read the signed catalog directly and check the app while holding the lock.

use super::{Outcome, absent, directory, exchange, identity, state};
use crate::{api::CaskRecord, config::Config, index};
use anyhow::{Context as _, Result, bail, ensure};
use serde::Deserialize;
use serde_json::{Value, json};
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

mod compact;
#[cfg(target_os = "macos")]
mod macos;
mod stages;
#[cfg(test)]
mod tests;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Plan {
    token: String,
    from: String,
    version: String,
    app: String,
    bundle_id: String,
    team_id: String,
    build: String,
    pkg: Option<Installer>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Installer {
    file: String,
    id: String,
    release_key: String,
    channel_key: String,
    channel: String,
}

impl Installer {
    fn valid(&self, plan: &Plan) -> bool {
        // Keys are top-level plist strings, also used in a signing requirement.
        let key = |s: &str| {
            s.len() <= 64
                && s.starts_with(|c: char| c.is_ascii_alphabetic())
                && s.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
                && !matches!(s, "CFBundleVersion" | "CFBundleIdentifier")
        };
        basename(&self.file, ".pkg")
            && identifier(&self.id)
            && self.id.contains('.')
            && self.id.starts_with(|c: char| c.is_ascii_alphabetic())
            && key(&self.release_key)
            && key(&self.channel_key)
            && self.release_key != self.channel_key
            && !self.channel.is_empty()
            && self.channel.len() <= 64
            && self
                .channel
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
            && plan.from.split('.').count() == 4
            && plan.version.split('.').count() == 4
            && plan.version.rsplit('.').next() == Some(plan.build.as_str())
    }
}

fn numeric(s: &str) -> bool {
    s.len() <= 64
        && s.split('.')
            .all(|v| !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit()))
}

fn advances(old: &str, new: &str) -> bool {
    // Compare arbitrary-length decimal components, including leading zeroes.
    fn parts(s: &str) -> impl Iterator<Item = (usize, &str)> {
        s.split('.').map(|p| {
            let n = p.trim_start_matches('0');
            (n.len(), n)
        })
    }
    numeric(old) && numeric(new) && parts(old).cmp(parts(new)).is_lt()
}

fn identifier(s: &str) -> bool {
    s.len() <= 255
        && s.split('.')
            .all(|p| !p.is_empty() && p.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-'))
}

fn basename(name: &str, suffix: &str) -> bool {
    name.len() <= 255
        && name.ends_with(suffix)
        && !name.starts_with('.')
        && !name.chars().any(|c| c == '/' || c == ':' || c.is_control())
}

impl Plan {
    fn read(token: &str, input: impl Read) -> Result<Self> {
        let mut bytes = Vec::new();
        input.take(4097).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() <= 4096,
            "Invalid usage: expectations exceed 4096 bytes"
        );
        // Struct deserialization alone also accepts positional arrays.
        ensure!(
            serde_json::from_slice::<Value>(&bytes)
                .is_ok_and(|v| v.is_object() && v.get("pkg").is_none_or(Value::is_object)),
            "Invalid usage: expected a receipt object"
        );
        let plan: Self = serde_json::from_slice(&bytes)
            .map_err(|_| anyhow::anyhow!("Invalid usage: invalid receipt expectations"))?;
        ensure!(
            plan.token == token
                && identifier(&plan.bundle_id)
                && plan.team_id.len() == 10
                && plan
                    .team_id
                    .bytes()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
                && basename(&plan.app, ".app")
                && numeric(&plan.build)
                && plan.from.contains('.')
                && plan.version.contains('.')
                && advances(&plan.from, &plan.version)
                && plan.pkg.as_ref().is_none_or(|pkg| pkg.valid(&plan)),
            "Invalid usage: invalid identity or version transition"
        );
        Ok(plan)
    }

    fn app_path(&self) -> PathBuf {
        Path::new("/Applications").join(&self.app)
    }

    // Validate raw tuples before normalizing them. Extra arguments and blocks
    // cannot safely be reconstructed from a compact installed definition.
    fn actions(&self, cask: &CaskRecord) -> Result<Value> {
        ensure!(
            cask.tap_string.as_deref() == Some("homebrew/cask")
                && cask.auto_updates == Some(true)
                && !cask.is_disabled()
                && cask.version() == self.version
                && cask.renames.is_empty()
                && cask.language_variations.is_empty()
                && cask
                    .checksum()
                    .is_some_and(|s| s.len() == 64 && s.bytes().all(|c| c.is_ascii_hexdigit())),
            "no exact signed catalog match"
        );
        let mut raw = cask.raw_artifacts.as_slice();
        if let Some(pkg) = &self.pkg {
            let [remove, install, zap] = raw else {
                bail!("expected uninstall, one installer and zap");
            };
            ensure!(
                install == &json!([":pkg", [&pkg.file]])
                    && remove[1][":pkgutil"].as_str() == Some(&pkg.id),
                "unexpected installer or package identifier"
            );
            // Compact receipts retain the removal instructions, not the pkg.
            return Ok(Value::Array(vec![
                directive(remove, "uninstall", Some(&pkg.id))?,
                directive(zap, "zap", None)?,
            ]));
        }
        let mut actions = Vec::new();
        if raw.first().is_some_and(|a| a[0] == ":uninstall") {
            actions.push(directive(&raw[0], "uninstall", None)?);
            raw = &raw[1..];
        }
        ensure!(
            matches!(raw, [_] | [_, _]) && raw[0] == json!([":app", [&self.app]]),
            "expected one plain app artifact"
        );
        actions.push(json!({"app":[&self.app]}));
        if let [_, zap] = raw {
            actions.push(directive(zap, "zap", None)?);
        }
        Ok(Value::Array(actions))
    }
}

fn directive(tuple: &Value, name: &str, pkg_id: Option<&str>) -> Result<Value> {
    ensure!(
        tuple.as_array().is_some_and(|a| a.len() == 2) && tuple[0] == format!(":{name}"),
        "unexpected cask directive"
    );
    let mut map = serde_json::Map::new();
    for (key, value) in tuple[1].as_object().context("invalid directive")? {
        let key = key.strip_prefix(':').context("invalid directive key")?;
        ensure!(
            (matches!(key, "quit" | "launchctl" | "delete" | "trash" | "rmdir")
                || (key == "pkgutil" && pkg_id.is_some() && value.as_str() == pkg_id))
                && (value.is_string()
                    || value
                        .as_array()
                        .is_some_and(|a| a.iter().all(Value::is_string))),
            "unsupported uninstall or zap action"
        );
        map.insert(key.to_owned(), value.clone());
    }
    Ok(json!({(name):[map]}))
}

#[cfg(target_os = "macos")]
const NO_LINKS: i32 = libc::O_NOFOLLOW_ANY;
#[cfg(not(target_os = "macos"))]
const NO_LINKS: i32 = libc::O_NOFOLLOW;

fn read_file(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let flags = NO_LINKS | libc::O_NONBLOCK;
    let file = File::options().read(true).custom_flags(flags).open(path)?;
    let m = file.metadata()?;
    ensure!(
        m.is_file() && m.len() <= limit && m.nlink() == 1,
        "unexpected file type, size or link count"
    );
    let mut bytes = Vec::with_capacity(m.len() as usize);
    (&file).take(limit + 1).read_to_end(&mut bytes)?;
    let now = path.symlink_metadata()?;
    ensure!(
        bytes.len() as u64 == m.len()
            && now.len() == m.len()
            && now.nlink() == 1
            && (m.dev(), m.ino(), m.ctime(), m.ctime_nsec())
                == (now.dev(), now.ino(), now.ctime(), now.ctime_nsec()),
        "file changed during read"
    );
    Ok(bytes)
}

/// Verify the caller's expectations. Neither an untrusted index nor the app
/// being examined can supply its own expected identity.
pub fn verified(config: &Config, token: &str, input: impl Read) -> Result<Outcome> {
    crate::cellar::check_package_name(token)?;
    let plan = Plan::read(token, input)?;
    ensure!(
        cfg!(target_os = "macos"),
        "verified receipt refresh requires macOS"
    );
    ensure!(
        std::env::var_os("HOMEBREW_NO_INSTALL_FROM_API").is_none(),
        "verified refresh needs the signed API catalog"
    );
    let tag = config.platform.bottle_tag();
    let catalog = index::jws_path(&config.paths.api_cache(), &tag);
    let limit = 64 * 1024 * 1024;
    let bytes = read_file(&catalog, limit).context("read local signed catalog")?;
    let record = index::verified_cask(&bytes, &tag, token)?;
    let actions = plan.actions(&record)?;
    let app = plan.app_path();
    let app_id = identity(&app)?;
    transact(config, &plan, &actions, || {
        ensure!(
            directory(&app) && app.canonicalize()? == app && identity(&app)? == app_id,
            "unexpected application directory"
        );
        #[cfg(target_os = "macos")]
        macos::verify(&plan)?;
        ensure!(
            read_file(&catalog, limit)? == bytes
                && identity(&app)? == app_id
                && app.canonicalize()? == app,
            "application or signed catalog changed"
        );
        Ok(())
    })
}

// Open each directory relative to its verified parent. A symlink to another
// directory must not receive even the lock file if we reject the receipt.
fn lock(prefix: &Path, path: &Path) -> Result<File> {
    use rustix::fs::{Mode, OFlags, mkdirat, openat};
    let mut dir = File::options()
        .read(true)
        .custom_flags(NO_LINKS | libc::O_DIRECTORY)
        .open(prefix)?;
    let parent = path.parent().context("missing lock directory")?;
    for part in parent.strip_prefix(prefix)?.iter() {
        let open = || {
            openat(
                &dir,
                part,
                OFlags::DIRECTORY | OFlags::CLOEXEC | OFlags::NOFOLLOW,
                Mode::empty(),
            )
        };
        dir = File::from(match open() {
            Err(rustix::io::Errno::NOENT) => {
                match mkdirat(&dir, part, Mode::from_raw_mode(0o755)) {
                    Ok(()) | Err(rustix::io::Errno::EXIST) => (),
                    Err(e) => return Err(e.into()),
                }
                open()?
            }
            other => other?,
        });
    }
    let file = File::from(openat(
        &dir,
        path.file_name().context("missing lock name")?,
        OFlags::CREATE | OFlags::WRONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::from_raw_mode(0o644),
    )?);
    ensure!(file.metadata()?.is_file(), "invalid cask lock");
    file.try_lock()
        .context("another brew or fm process is installing this cask")?;
    Ok(file)
}

fn transact(
    config: &Config,
    plan: &Plan,
    actions: &Value,
    mut verify: impl FnMut() -> Result<()>,
) -> Result<Outcome> {
    let paths = &config.paths;
    let token = &plan.token;
    crate::cask::guard(&paths.caskroom)?;
    let rack = paths.caskroom.join(token);
    let root = if plan.pkg.is_some() {
        rack.join(".metadata")
    } else {
        rack.clone()
    };
    ensure!(
        directory(&root) && root.canonicalize()? == root,
        "missing or redirected cask directory"
    );
    let pin = state::pin_path(paths, token);
    let lock_path = paths.locks().join(format!("{token}.cask.lock"));
    let file = lock(&paths.prefix, &lock_path)?;
    let held = file.metadata()?;
    let owns_lock = || {
        file.metadata().is_ok_and(|m| m.nlink() == 1)
            && identity(&lock_path).ok() == Some((held.dev(), held.ino()))
            && lock_path.canonicalize().ok().as_ref() == Some(&lock_path)
    };
    let allowed =
        || owns_lock() && pin.parent().is_some_and(|p| absent(p) || directory(p)) && absent(&pin);
    ensure!(allowed(), "pinned cask or invalid lock");
    let id = identity(&root)?;
    let before = compact::Tree::read(&root)?;
    let next = before.updated(plan, actions)?;
    let mut stages = plan
        .pkg
        .as_ref()
        .map(|_| stages::Stages::inspect(&rack, plan, next.is_none()))
        .transpose()?;
    let unchanged =
        |path: &Path, tree: &compact::Tree| compact::Tree::read(path).is_ok_and(|t| t == *tree);
    let Some(after) = next else {
        verify()?;
        if let Some(stages) = &stages {
            stages.check()?;
        }
        ensure!(
            allowed() && identity(&root)? == id && unchanged(&root, &before),
            "cask changed during verification"
        );
        return Ok(Outcome::Current(plan.version.clone()));
    };
    ensure!(
        after.updated(plan, actions)?.is_none(),
        "invalid replacement receipt"
    );
    let _deferred = crate::interrupt::defer();
    let temp = tempfile::Builder::new()
        .prefix(".refresh-")
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir_in(&paths.caskroom)?;
    let ready = temp.path().join("ready");
    before.stage(&root, &ready, plan, &after)?;
    let replacement = identity(&ready)?;
    let first = verify();
    if !fs::read_dir(temp.path()).is_ok_and(|entries| entries.count() == 1)
        || identity(&ready).ok() != Some(replacement)
        || !unchanged(&ready, &after)
    {
        bail!(
            "staged receipt changed. Recovery copy retained at {}",
            temp.keep().display()
        );
    }
    first?;
    ensure!(
        unchanged(&root, &before) && identity(&root)? == id && allowed(),
        "cask changed while staging"
    );
    let mut publish = || -> Result<()> {
        if let Some(stages) = &mut stages {
            stages.prepare(temp.path())?;
            ensure!(
                allowed() && identity(&root)? == id && unchanged(&root, &before),
                "cask changed during installer staging"
            );
        }
        exchange(&root, &ready)
    };
    if let Err(error) = publish() {
        if let Some(stages) = &stages
            && owns_lock()
        {
            stages.undo()?;
        }
        return Err(error);
    }
    // Until both snapshots are confirmed, never let TempDir drop the backup.
    let backup = temp.keep();
    let checked = verify().and_then(|_| stages.as_ref().map_or(Ok(()), |s| s.check()));
    if !owns_lock()
        || identity(&root).ok() != Some(replacement)
        || identity(&ready).ok() != Some(id)
        || !unchanged(&root, &after)
        || !unchanged(&ready, &before)
        || !fs::read_dir(&backup).is_ok_and(|entries| entries.count() == 1)
    {
        bail!(
            "concurrent receipt change. Recovery copy retained at {}",
            backup.display()
        );
    }
    if checked.is_err() || !allowed() {
        exchange(&root, &ready).with_context(|| {
            format!(
                "rollback failed. Recovery copy retained at {}",
                backup.display()
            )
        })?;
        ensure!(
            identity(&root).ok() == Some(id)
                && identity(&ready).ok() == Some(replacement)
                && unchanged(&root, &before)
                && unchanged(&ready, &after)
                && owns_lock(),
            "cask changed during rollback. Recovery copy retained at {}",
            backup.display()
        );
        fs::remove_dir_all(&ready)?;
        fs::remove_dir(&backup)?;
        if let Some(stages) = &stages
            && owns_lock()
        {
            stages.undo()?;
        }
        checked?;
        bail!("pin changed during receipt refresh");
    }
    fs::remove_dir_all(&ready)?;
    fs::remove_dir(&backup)?;
    Ok(Outcome::Refreshed {
        before: plan.from.clone(),
        after: plan.version.clone(),
    })
}
