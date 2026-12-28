//! `fm self-update`: replace the running `fm`/`ferment` binaries with the
//! latest GitHub release, verified against its published sha256. `fm upgrade`
//! without package names also runs it, after upgrading packages.

use super::Ctx;
use crate::args::Args;
use anyhow::{Context as _, Result, bail};
use ferment_core::ui;
use std::path::{Path, PathBuf};

const REPOSITORY: &str = "racetozero/ferment";
const TAP_FORMULA: &str = "racetozero/tap/ferment";

/// The release target triple of this build.
fn target_triple() -> &'static str {
    match (
        std::env::consts::OS,
        std::env::consts::ARCH,
        cfg!(target_env = "musl"),
    ) {
        ("macos", "aarch64", _) => "aarch64-apple-darwin",
        ("macos", _, _) => "x86_64-apple-darwin",
        ("linux", "aarch64", true) => "aarch64-unknown-linux-musl",
        ("linux", "aarch64", false) => "aarch64-unknown-linux-gnu",
        ("linux", _, true) => "x86_64-unknown-linux-musl",
        _ => "x86_64-unknown-linux-gnu",
    }
}

fn parse_version(text: &str) -> Option<semver::Version> {
    semver::Version::parse(text.trim().trim_start_matches('v')).ok()
}

/// The latest release tag, read from the `/releases/latest` redirect so no
/// GitHub API token or rate limit is involved.
async fn latest_version(client: &reqwest::Client, releases: &str) -> Result<semver::Version> {
    let response = client
        .get(format!("{releases}/latest"))
        .send()
        .await
        .with_context(|| format!("check {releases}/latest for the newest ferment release"))?
        .error_for_status()
        .context("GitHub did not return the latest ferment release")?;
    let final_url = response.url().as_str().trim_end_matches('/').to_owned();
    let tag = final_url.rsplit('/').next().unwrap_or("");
    parse_version(tag).with_context(|| {
        format!("the latest release URL {final_url} does not end in a version tag")
    })
}

/// Where the version check result is cached between runs.
pub fn version_cache(ctx: &Ctx) -> PathBuf {
    ctx.config.paths.cache.join("ferment/latest-version")
}

/// Refresh the cached latest version (called by `fm update`). Errors are
/// silent: the check must never break `update`.
pub async fn refresh_version_cache(path: PathBuf) {
    let releases = format!("https://github.com/{REPOSITORY}/releases");
    let Ok(client) = ferment_core::http::client() else {
        return;
    };
    if let Ok(version) = latest_version(&client, &releases).await
        && let Some(parent) = path.parent()
        && std::fs::create_dir_all(parent).is_ok()
    {
        let _ = std::fs::write(&path, version.to_string());
    }
}

/// A one-line notice when the cached latest version is newer.
pub fn update_notice(ctx: &Ctx) -> Option<String> {
    let cached = std::fs::read_to_string(version_cache(ctx)).ok()?;
    let latest = parse_version(&cached)?;
    let current = parse_version(env!("CARGO_PKG_VERSION"))?;
    (latest > current).then(|| {
        let command = if installed_by_package_manager().is_some() {
            format!("fm upgrade {TAP_FORMULA}")
        } else {
            "fm self-update".to_owned()
        };
        format!("A new ferment release is available: {current} -> {latest}. Run `{command}`.")
    })
}

/// The running binary, and whether it was removed while it ran. Linux names
/// such a binary `<path> (deleted)`: when `fm upgrade` upgrades the
/// `racetozero/tap/ferment` formula, the old keg it runs from is removed.
fn running_exe() -> std::io::Result<(PathBuf, bool)> {
    let exe = std::env::current_exe()?;
    Ok(
        match exe
            .to_str()
            .and_then(|path| path.strip_suffix(" (deleted)"))
        {
            Some(path) => (PathBuf::from(path), true),
            None => (exe, false),
        },
    )
}

/// `Some(keg path)` when this binary lives in a Homebrew/ferment Cellar.
fn installed_by_package_manager() -> Option<PathBuf> {
    let (exe, _) = running_exe().ok()?;
    // A removed binary cannot be resolved, but Linux gives its real path.
    let exe = std::fs::canonicalize(&exe).unwrap_or(exe);
    exe.ancestors()
        .find(|dir| {
            dir.parent()
                .is_some_and(|rack| rack.ends_with("Cellar/ferment"))
        })
        .map(Path::to_path_buf)
}

pub fn self_update(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let check = args.flag(&["--check"]);
    let json = args.flag(&["--json"]);
    if json && !check {
        bail!("Invalid usage: --json requires --check");
    }
    let force = args.flag(&["--force", "-f"]);
    let requested = args.value("--version");
    args.named()?;
    if cfg!(debug_assertions) && !force {
        bail!(
            "`fm self-update` is disabled in debug builds. Install a release build, or pass --force to replace this binary anyway"
        );
    }
    if let Some(keg) = installed_by_package_manager() {
        bail!(
            "ferment at {} was installed by a package manager, so `fm self-update` will not replace it.\nRun `fm upgrade {TAP_FORMULA}` instead",
            keg.display()
        );
    }

    let releases = releases_url();
    let current = parse_version(env!("CARGO_PKG_VERSION")).context("parse this build's version")?;
    let runtime = ferment_core::runtime()?;
    let client = ferment_core::http::client()?;
    let target = match requested {
        Some(text) => parse_version(&text)
            .with_context(|| format!("--version {text} is not a version such as 0.2.0"))?,
        None => runtime.block_on(latest_version(&client, &releases))?,
    };
    if check {
        let available = target > current;
        if json {
            let result = serde_json::json!({
                "current_version": current.to_string(),
                "target_version": target.to_string(),
                "update_available": available,
            });
            println!("{result}");
        } else if available {
            println!("ferment {current} -> {target} is available. Run `fm self-update`.");
        } else {
            println!("ferment {current} is up to date.");
        }
        return Ok(u8::from(available));
    }
    if target == current && !force {
        println!("ferment {current} is up to date.");
        return Ok(0);
    }
    // The packages are upgraded already; a failed ferment update is reported
    // but does not turn their upgrade into an error.
    install_release(ctx, &runtime, &client, &releases, &current, &target).or_else(|error| {
        ui::error(&format!("ferment was not updated: {error:#}"));
        Ok(1)
    })
}

fn releases_url() -> String {
    std::env::var("FERMENT_RELEASES_URL")
        .unwrap_or_else(|_| format!("https://github.com/{REPOSITORY}/releases"))
}

/// The ferment step of `fm upgrade` without package names: install a newer
/// release when the install script (not a package manager) installed this
/// binary. A package manager install is a tap formula, which `fm upgrade`
/// upgrades with the other packages. A failed check warns and never fails the
/// upgrade. `FERMENT_NO_SELF_UPDATE=1` turns the step off.
pub fn upgrade_self(ctx: &mut Ctx, dry_run: bool) -> Result<u8> {
    if cfg!(debug_assertions)
        || std::env::var_os("FERMENT_NO_SELF_UPDATE").is_some_and(|value| !value.is_empty())
        || installed_by_package_manager().is_some()
    {
        return Ok(0);
    }
    let Some(current) = parse_version(env!("CARGO_PKG_VERSION")) else {
        return Ok(0);
    };
    let releases = releases_url();
    let runtime = ferment_core::runtime()?;
    let client = ferment_core::http::client()?;
    let target = match runtime.block_on(latest_version(&client, &releases)) {
        Ok(target) => target,
        Err(error) => {
            ui::warn(&format!(
                "could not check for a new ferment release: {error:#}. Run `fm self-update` later to update ferment"
            ));
            return Ok(0);
        }
    };
    if target <= current {
        return Ok(0);
    }
    if dry_run {
        println!("Would upgrade ferment {current} -> {target}");
        return Ok(0);
    }
    // The packages are upgraded already; a failed ferment update is reported
    // but does not turn their upgrade into an error.
    install_release(ctx, &runtime, &client, &releases, &current, &target).or_else(|error| {
        ui::error(&format!("ferment was not updated: {error:#}"));
        Ok(1)
    })
}

/// Download the release archive for this platform, verify its checksum, and
/// replace the running binary and its sibling (`fm` and `ferment`).
fn install_release(
    ctx: &Ctx,
    runtime: &tokio::runtime::Runtime,
    client: &reqwest::Client,
    releases: &str,
    current: &semver::Version,
    target: &semver::Version,
) -> Result<u8> {
    let triple = target_triple();
    let archive = format!("ferment-{triple}.tar.gz");
    let base = format!("{releases}/download/v{target}");
    ui::ohai(&format!("Downloading ferment {target} for {triple}"));
    let (bytes, checksum) = runtime.block_on(async {
        let get = |url: String| {
            let client = client.clone();
            async move {
                let response = client
                    .get(&url)
                    .send()
                    .await
                    .with_context(|| format!("download {url}"))?;
                let response = response
                    .error_for_status()
                    .with_context(|| format!("{url} is not available"))?;
                anyhow::Ok(
                    response
                        .bytes()
                        .await
                        .with_context(|| format!("read {url}"))?,
                )
            }
        };
        tokio::try_join!(
            get(format!("{base}/{archive}")),
            get(format!("{base}/{archive}.sha256"))
        )
    })?;
    let expected = String::from_utf8_lossy(&checksum)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    let actual = ferment_core::sha256_hex(&bytes);
    if expected.len() != 64 || actual != expected {
        bail!(
            "{archive} failed checksum verification (expected {expected}, got {actual}). Nothing was replaced; try again later"
        );
    }

    let staging = tempfile::tempdir().context("create a staging directory for the update")?;
    tar::Archive::new(flate2::read::GzDecoder::new(&bytes[..]))
        .unpack(staging.path())
        .with_context(|| format!("extract {archive}"))?;
    let find = |name: &str| {
        [
            staging.path().join(format!("ferment-{triple}")).join(name),
            staging.path().join(name),
        ]
        .into_iter()
        .find(|path| path.is_file())
    };
    let (exe, removed) = running_exe().context("find the running ferment binary")?;
    if removed {
        bail!(
            "{} was removed or replaced while fm ran, so it cannot be updated in place; nothing was replaced.\nRun `fm --version` to see the installed version, and `fm self-update` to update it",
            exe.display()
        );
    }
    // `self_replace` follows a link without resolving a relative target, so
    // through `brew` (an `fm install-alias` link) it could replace another file.
    if exe
        .symlink_metadata()
        .is_ok_and(|meta| meta.file_type().is_symlink())
    {
        let real = std::fs::canonicalize(&exe).unwrap_or_else(|_| exe.clone());
        bail!(
            "{} is a link, and self-update replaces only the binary it runs as.\nRun `{} self-update` instead",
            exe.display(),
            real.display()
        );
    }
    let running_name = exe
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("fm")
        .to_owned();
    let new_running = find(&running_name)
        .with_context(|| format!("{archive} does not contain {running_name}"))?;
    // Check that the new binary runs on this system before replacing anything.
    std::process::Command::new(&new_running)
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .with_context(|| {
            format!(
                "the downloaded {running_name} does not run on this system; nothing was replaced"
            )
        })?;
    // Stage the sibling binary (`ferment` next to `fm`, or the reverse)
    // before anything is replaced, so a failure leaves both at the old
    // version instead of one old and one new.
    let mut staged = Vec::new();
    for sibling in ["fm", "ferment"] {
        let installed = exe.with_file_name(sibling);
        if sibling == running_name || !installed.exists() {
            continue;
        }
        let Some(new) = find(sibling) else { continue };
        let temp = installed.with_file_name(format!(".{sibling}.update"));
        if let Err(error) = std::fs::copy(&new, &temp) {
            let _ = std::fs::remove_file(&temp);
            for (temp, _) in &staged {
                let _ = std::fs::remove_file(temp);
            }
            return Err(error).with_context(|| {
                format!(
                    "stage {}; nothing was replaced. Check that you can write to {}",
                    installed.display(),
                    exe.parent().unwrap_or(&exe).display()
                )
            });
        }
        staged.push((temp, installed));
    }
    if let Err(error) = self_replace::self_replace(&new_running) {
        for (temp, _) in &staged {
            let _ = std::fs::remove_file(temp);
        }
        return Err(error).context("replace the running ferment binary; nothing was replaced");
    }
    for (temp, installed) in staged {
        std::fs::rename(&temp, &installed).with_context(|| {
            format!(
                "replace {}. Run `fm self-update --force` to finish the update",
                installed.display()
            )
        })?;
    }
    let _ = std::fs::remove_file(version_cache(ctx));
    println!("Updated ferment {current} -> {target}.");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_parse_with_or_without_v() {
        assert_eq!(parse_version("v0.2.0"), Some(semver::Version::new(0, 2, 0)));
        assert_eq!(
            parse_version("0.2.0\n"),
            Some(semver::Version::new(0, 2, 0))
        );
        assert!(parse_version("latest").is_none());
        assert!(target_triple().contains('-'));
    }
}
