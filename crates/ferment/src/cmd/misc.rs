//! Small brew commands: `tab`, `which-formula`, `analytics` and `docs`.

use super::Ctx;
use crate::args::Args;
use anyhow::{Context as _, Result, bail};
use ferment_core::cellar::{self, Receipt};
use ferment_core::ui;
use std::io::IsTerminal as _;
use std::time::{Duration, SystemTime};

/// `fm tab --installed-on-request | --no-installed-on-request <name>...`:
/// mark installed formulae (or casks) so `autoremove` keeps or may remove them.
/// `fm tab --refresh --cask` updates receipts independently of request flags.
pub fn tab(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let on = args.flag(&["--installed-on-request"]);
    let off = args.flag(&["--no-installed-on-request"]);
    let formula_only = args.flag(&["--formula", "--formulae"]);
    let cask_only = args.flag(&["--cask", "--casks"]);
    let refresh = args.flag(&["--refresh"]);
    let expect = refresh && args.flag(&["--expect-stdin"]);
    let json = refresh && (args.flag(&["--json"]) || args.agent);
    let names = args.named()?;
    if refresh {
        if on || off || formula_only || !cask_only || names.is_empty() {
            bail!("Invalid usage: fm tab --refresh --cask [--json] <cask> [...]");
        }
        return refresh_receipts(ctx, names, json, expect);
    }
    if formula_only && cask_only {
        bail!(
            "Invalid usage: Options --formula and --cask are mutually exclusive.\nUse one of them, or neither to match both kinds"
        );
    }
    if on && off {
        bail!(
            "Invalid usage: Options --installed-on-request and --no-installed-on-request are mutually exclusive.\nUse --installed-on-request to keep a formula, or --no-installed-on-request to let `fm autoremove` remove it"
        );
    }
    if !on && !off {
        bail!(
            "Invalid usage: No marking option specified.\nUse --installed-on-request or --no-installed-on-request, for example: fm tab --installed-on-request wget"
        );
    }
    if names.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 installed formula or cask argument.\nExample: fm tab --installed-on-request wget"
        );
    }
    let paths = ctx.config.paths.clone();
    // Each name resolves to the receipt file it changes.
    let mut targets = Vec::new();
    let mut not_installed = Vec::new();
    for name in &names {
        let keg = (!cask_only)
            .then(|| cellar::current_keg(&paths, name))
            .flatten();
        let cask_receipt = paths
            .caskroom
            .join(name)
            .join(".metadata/INSTALL_RECEIPT.json");
        match keg {
            Some(keg) => targets.push((name.clone(), keg.receipt_path(), false)),
            None if !formula_only && paths.caskroom.join(name).is_dir() => {
                cellar::check_package_name(name)?;
                targets.push((name.clone(), cask_receipt, true))
            }
            None => not_installed.push(name.clone()),
        }
    }
    if !not_installed.is_empty() {
        let verb = if not_installed.len() == 1 {
            "is"
        } else {
            "are"
        };
        let list = match not_installed.as_slice() {
            [one] => one.clone(),
            [rest @ .., last] => format!("{} and {last}", rest.join(", ")),
            [] => String::new(),
        };
        bail!("{list} {verb} not installed.\nRun `fm list` to see what is installed");
    }
    let wanted = on;
    let status = if wanted {
        "installed on request"
    } else {
        "not installed on request"
    };
    for (name, receipt, cask) in targets {
        // Serialize read-modify-write with cask upgrades and receipt refreshes.
        let _lock = if cask {
            let root = paths.caskroom.join(&name).canonicalize()?;
            if root.parent() != Some(paths.caskroom.canonicalize()?.as_path()) {
                bail!("Invalid cask directory for {name}");
            }
            let token = root
                .file_name()
                .and_then(|n| n.to_str())
                .context("invalid cask name")?;
            Some(
                ferment_core::install::package_lock(&ctx.config, token, "cask")?
                    .context("cannot open the cask lock")?,
            )
        } else {
            None
        };
        // Casks store runtime_dependencies as an object, not the formula
        // receipt's array. Only the request flag matters here.
        let current = if cask {
            ferment_core::cask::state::read_json(&receipt)
                .filter(serde_json::Value::is_object)
                .map(|tab| tab["installed_on_request"].as_bool().unwrap_or(true))
        } else {
            Receipt::read(&receipt).map(|r| r.on_request())
        };
        let Some(current) = current else {
            bail!(
                "Tab file for {name} does not exist or is not valid JSON: {}\nReinstall it with `fm reinstall {name}` to write a new one",
                receipt.display()
            );
        };
        if current == wanted {
            ui::ohai(&format!("{name} is already marked as {status}."));
            continue;
        }
        Receipt::set_on_request(&receipt, wanted)?;
        ui::ohai(&format!("{name} is now marked as {status}."));
    }
    Ok(0)
}

/// Resolve only the names supplied by the caller. Reject conflicting origins
/// before doing any work, including when a bare name precedes both of them.
fn refresh_receipts(ctx: &Ctx, names: Vec<String>, json: bool, expect: bool) -> Result<u8> {
    use ferment_core::cask::refresh::{self, Outcome};
    use ferment_core::tap::{self, TapName};
    use serde_json::json;

    if expect && names.len() != 1 {
        bail!("Invalid usage: --expect-stdin requires exactly one cask");
    }
    let mut requests: Vec<(String, Option<TapName>)> = Vec::new();
    for name in names {
        let (token, tap) = if name.contains('/') {
            let (tap, token) = tap::split_full_name(&name)
                .filter(|(tap, _)| !tap.repo.is_empty())
                .with_context(|| format!("Invalid usage: invalid cask name: {name:?}"))?;
            (token, Some(tap))
        } else {
            (name.to_ascii_lowercase(), None)
        };
        if !token.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            || !token
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._@+-".contains(&c))
        {
            bail!("Invalid usage: invalid cask name: {name:?}");
        }
        if let Some((_, prior)) = requests.iter_mut().find(|(t, _)| *t == token) {
            if prior.is_some() && tap.is_some() && *prior != tap {
                bail!("Invalid usage: conflicting taps for {token}");
            }
            if prior.is_none() {
                *prior = tap;
            }
        } else {
            requests.push((token, tap));
        }
    }

    let index = if expect {
        None
    } else {
        ferment_core::store::cached_index(&ctx.config)
    };
    let mut rows = Vec::new();
    let mut code = 0;
    for (token, tap) in requests {
        let result = if expect {
            if tap.is_some_and(|t| t.full() != "homebrew/cask") || std::io::stdin().is_terminal() {
                bail!("Invalid usage: --expect-stdin requires an official cask and JSON on stdin");
            }
            refresh::verified(&ctx.config, &token, std::io::stdin().lock())
        } else {
            refresh::named(&ctx.config, index.as_ref(), &token, tap.as_ref())
        };
        let (message, row) = match result {
            Ok(Outcome::Refreshed { before, after }) => (
                format!("Refreshed {token} receipt ({before} -> {after})"),
                json!({"token":token, "status":"refreshed", "before":before, "after":after}),
            ),
            Ok(Outcome::Current(version)) => (
                format!("{token} receipt is current ({version})"),
                json!({"token":token, "status":"current", "version":version}),
            ),
            Ok(Outcome::Skipped(reason)) => {
                if expect {
                    code = 1;
                }
                (
                    format!("Skipping {token}: {reason}"),
                    json!({"token":token, "status":"skipped", "reason":reason}),
                )
            }
            Err(error) => {
                code = 1;
                ui::error(&format!("Could not refresh {token}: {error:#}"));
                if json {
                    rows.push(
                        json!({"token":token,"status":"error","reason":crate::agent::classify(&error).name()}),
                    );
                }
                continue;
            }
        };
        if json {
            rows.push(row);
        } else if !ctx.quiet {
            ui::ohai(&message);
        }
    }
    if json {
        ui::say(format_args!("{}", json!({"casks": rows})));
    }
    Ok(code)
}

/// `fm which-formula [--explain] <command>...`: the formulae that provide a
/// command, from Homebrew's `internal/executables.txt`.
pub fn which_formula(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let explain = args.flag(&["--explain"]);
    let commands = args.named()?;
    if commands.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 command argument.\nExample: fm which-formula wget"
        );
    }
    let text = executables_database(ctx)?;
    let tty = std::io::stdout().is_terminal();
    let color = ui::stdout_color();
    for command in &commands {
        let formulae = providers(&text, command);
        if formulae.is_empty() {
            return Ok(1);
        }
        if explain {
            let missing: Vec<&str> = formulae
                .into_iter()
                .filter(|name| !ctx.config.paths.cellar.join(name).is_dir())
                .collect();
            match missing.as_slice() {
                [] => return Ok(1),
                [one] => println!(
                    "The program '{command}' is currently not installed. You can install it by typing:\n  fm install {one}"
                ),
                many => {
                    println!("The program '{command}' can be found in the following formulae:");
                    for name in many {
                        println!("  * {name}");
                    }
                    println!("Try: fm install <selected formula>");
                }
            }
            continue;
        }
        for name in formulae {
            let installed = ctx.config.paths.cellar.join(name).is_dir();
            if !tty {
                println!("{name}");
            } else if !ui::emoji() {
                let label = if installed {
                    "installed"
                } else {
                    "uninstalled"
                };
                match (color, installed) {
                    (true, true) => println!("\x1b[32m\x1b[1m{name} ({label})\x1b[0m"),
                    (true, false) => println!("\x1b[31m\x1b[1m{name} ({label})\x1b[0m"),
                    (false, _) => println!("{name} ({label})"),
                }
            } else {
                match (color, installed) {
                    (true, true) => println!("\x1b[1m{name} \x1b[32m✔\x1b[0m"),
                    (true, false) => println!("\x1b[1m{name} \x1b[31m✘\x1b[0m"),
                    (false, true) => println!("{name} ✔"),
                    (false, false) => println!("{name} ✘"),
                }
            }
        }
    }
    Ok(0)
}

/// Homebrew's `internal/executables.txt` (`formula(version):exe exe ...`),
/// refreshed like brew when stale.
pub(super) fn executables_database(ctx: &mut Ctx) -> Result<String> {
    let file = ctx
        .config
        .paths
        .api_cache()
        .join("internal/executables.txt");
    let stale = std::fs::metadata(&file)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_none_or(|age| {
            let seconds = std::env::var("HOMEBREW_API_AUTO_UPDATE_SECS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(450u64);
            age > Duration::from_secs(seconds)
        });
    let auto_update = std::env::var_os("HOMEBREW_NO_AUTO_UPDATE").is_none()
        && std::env::var_os("FERMENT_NO_AUTO_UPDATE").is_none();
    if !file.exists() || (stale && auto_update) {
        let fetched =
            ferment_core::runtime().and_then(|runtime| runtime.block_on(fetch_executables(&file)));
        if let Err(error) = fetched {
            if !file.exists() {
                return Err(error.context(
                    "The Homebrew executables database is unavailable. Run `fm which-formula` again with network access",
                ));
            }
            if ctx.verbose {
                ui::warn(&format!("could not refresh {}: {error:#}", file.display()));
            }
        }
    }
    std::fs::read_to_string(&file)
        .with_context(|| format!("read the executables database {}", file.display()))
}

/// Formulae whose executables include `command`.
pub(super) fn providers<'a>(text: &'a str, command: &str) -> Vec<&'a str> {
    text.lines()
        .filter_map(|line| {
            let (formula, executables) = line.split_once(':')?;
            let formula = formula.rsplit_once('(').map_or(formula, |(name, _)| name);
            (!formula.is_empty() && executables.split(' ').any(|name| name == command))
                .then_some(formula)
        })
        .collect()
}

/// Download `internal/executables.txt` into the API cache, with the stored
/// ETag; a 304 only restarts the refresh interval.
async fn fetch_executables(file: &std::path::Path) -> Result<()> {
    let url = format!(
        "{}/internal/executables.txt",
        ferment_core::store::api_domain()
    );
    let etag_file = file.with_extension("txt.etag");
    let client = ferment_core::http::client()?;
    let mut request = client.get(&url);
    if file.exists()
        && let Ok(etag) = std::fs::read_to_string(&etag_file)
        && !etag.trim().is_empty()
    {
        request = request.header("If-None-Match", etag.trim());
    }
    let response = request.send().await.with_context(|| {
        format!("download {url}. Check your network or proxy settings (HTTPS_PROXY)")
    })?;
    if response.status() == reqwest::StatusCode::NOT_MODIFIED {
        std::fs::File::options()
            .write(true)
            .open(file)
            .and_then(|handle| handle.set_modified(SystemTime::now()))
            .with_context(|| format!("update the modification time of {}", file.display()))?;
        return Ok(());
    }
    if !response.status().is_success() {
        bail!(
            "{url} returned HTTP {}. Try again later, or set HOMEBREW_API_DOMAIN to a mirror",
            response.status()
        );
    }
    let etag = response
        .headers()
        .get(reqwest::header::ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = response
        .bytes()
        .await
        .with_context(|| format!("read the response from {url}"))?;
    ferment_core::store::write_atomic(file, &body)?;
    if let Some(etag) = etag {
        ferment_core::store::write_atomic(&etag_file, etag.as_bytes())?;
    }
    Ok(())
}

/// `fm analytics [state|on|off]`. ferment never sends analytics, so the
/// state is always "disabled" and nothing is written.
pub fn analytics(_: &mut Ctx, args: &mut Args) -> Result<u8> {
    let named = args.named()?;
    match named.first().map(String::as_str) {
        None | Some("state") => {
            println!("InfluxDB analytics are disabled.");
            println!("Google Analytics were destroyed.");
            Ok(0)
        }
        Some("off") => Ok(0),
        Some("on") => bail!(
            "ferment never sends analytics, so `fm analytics on` has nothing to turn on. Run `fm analytics off` or `fm analytics state` instead"
        ),
        Some(other) => bail!(
            "Invalid usage: Unknown `fm analytics` subcommand: {other}\nUse one of: state, on, off"
        ),
    }
}

/// `fm docs`: open ferment's README with `HOMEBREW_BROWSER`, else
/// `open` (macOS) or `xdg-open` (Linux).
pub fn docs(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    args.named()?;
    let browser = std::env::var("HOMEBREW_BROWSER")
        .ok()
        .filter(|browser| !browser.is_empty())
        .unwrap_or_else(|| {
            if ctx.config.platform.is_macos() {
                "/usr/bin/open".to_owned()
            } else {
                "xdg-open".to_owned()
            }
        });
    let url = super::DOCS_URL;
    let status = std::process::Command::new(&browser)
        .arg(url)
        .status()
        .with_context(|| {
            format!("run `{browser} {url}`. Set HOMEBREW_BROWSER to a browser command, or open {url} yourself")
        })?;
    if !status.success() {
        bail!(
            "`{browser} {url}` failed with {status}. Set HOMEBREW_BROWSER to a working browser command, or open {url} yourself"
        );
    }
    Ok(0)
}
