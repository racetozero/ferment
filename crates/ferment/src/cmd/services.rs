//! `services`: list, start, stop, restart, run, kill, inspect and clean up
//! background services with launchd (macOS) or `systemctl --user` (Linux),
//! using the same files and labels as `brew services`.

use super::{Config, Ctx};
use crate::args::Args;
use anyhow::{Context as _, Result, bail};
use ferment_core::api::FormulaRecord;
use ferment_core::cellar;
use ferment_core::index::{self, Index, formula_flags};
use ferment_core::services::{Jobs, Manager, Service, ServiceSpec, System, plist_label};
use ferment_core::ui;
use serde_json::Value;
use std::io::IsTerminal as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

const BIN: &str = "fm services";

/// launchctl exit statuses that mean "stop waiting" (`ESRCH`, domain action
/// not supported) and "still in progress" (`EINPROGRESS`).
const ESRCH: i32 = 3;
const DOMAIN_ACTION_NOT_SUPPORTED: i32 = 125;
const EINPROGRESS: i32 = 36;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sub {
    List,
    Start,
    Stop,
    Restart,
    Run,
    Kill,
    Info,
    Cleanup,
}

/// Flags shared by the subcommands.
struct Options {
    file: Option<PathBuf>,
    keep: bool,
    no_wait: bool,
    max_wait: f64,
    verbose: bool,
}

/// The package index, only when it is already cached: listing services must
/// never start a download.
pub(super) fn cached_index(ctx: &mut Ctx) -> Option<&Index> {
    let api = ctx.config.paths.api_cache();
    let tag = ctx.config.platform.bottle_tag();
    if !index::jws_path(&api, &tag).exists() {
        return None;
    }
    ctx.index().ok()
}

/// The service block of an installed core formula. Tap kegs (whose receipt
/// names another tap) only have the service files in their keg.
fn spec_for(
    index: Option<&Index>,
    config: &Config,
    sys: &System,
    name: &str,
) -> Option<ServiceSpec> {
    let index = index?;
    let id = index.formula_id(name)?;
    if index.formula_flags(id) & formula_flags::HAS_SERVICE == 0 {
        return None;
    }
    let json = index.formula_json(id).ok()?;
    let keg = cellar::current_keg(&sys.paths, name);
    let tap = keg
        .as_ref()
        .and_then(|keg| keg.receipt())
        .and_then(|receipt| receipt.tap().map(str::to_owned));
    if tap.is_some_and(|tap| tap != "homebrew/core") {
        return None;
    }
    let record: FormulaRecord = serde_json::from_slice(&json).ok()?;
    let spec = ServiceSpec::from_record(name, &record, &sys.spec_context())?;
    // An installed version that is not the current one runs with its own
    // service block, from the formula kept in its keg, under today's names.
    let own = keg
        .filter(|keg| keg.version != index.formula_pkg_version(id))
        .and_then(|keg| {
            let dir = keg.path.join(".brew");
            let file = dir.join(format!("{name}.rb"));
            let source = std::fs::read_to_string(&file).ok()?;
            let host = ferment_core::tap::host(config);
            let formula = ferment_rb::load_formula_file(&source, &file, &dir, name, &host).ok()?;
            let record: FormulaRecord = serde_json::from_value(formula.to_api_record()).ok()?;
            ServiceSpec::from_record(name, &record, &sys.spec_context())
        });
    let Some(mut own) = own else {
        return Some(spec);
    };
    own.plist_name = spec.plist_name;
    own.plist_name_explicit = spec.plist_name_explicit;
    own.service_name = spec.service_name;
    own.service_name_explicit = spec.service_name_explicit;
    Some(own)
}

/// Every installed formula that has a service, sorted by name.
fn available(ctx: &mut Ctx, sys: &System) -> Vec<(String, Option<ServiceSpec>)> {
    let names = cellar::installed_formulae(&sys.paths);
    let config = ctx.config.clone();
    let index = cached_index(ctx);
    let specs = cellar::scan(&names, |name| {
        let spec = spec_for(index, &config, sys, name);
        Service::new(sys, name, spec.clone())
            .is_service()
            .then_some(spec)
    });
    names
        .into_iter()
        .zip(specs)
        .filter_map(|(name, spec)| Some((name, spec?)))
        .collect()
}

/// A named formula: installed racks first, then the index (aliases and
/// renames resolve to the canonical name).
fn resolve(ctx: &mut Ctx, sys: &System, name: &str) -> Result<(String, Option<ServiceSpec>)> {
    let config = ctx.config.clone();
    let index = cached_index(ctx);
    let canonical = if sys.paths.cellar.join(name).is_dir() {
        Some(name.to_owned())
    } else {
        index.and_then(|index| {
            index
                .resolve_formula(name)
                .map(|id| index.formula_name(id).to_owned())
        })
    };
    let Some(canonical) = canonical else {
        bail!(
            "No available formula with the name \"{name}\".\nCheck the spelling with `fm search {name}`, or run `fm update` if the formula is new"
        );
    };
    let spec = spec_for(index, &config, sys, &canonical);
    Ok((canonical, spec))
}

pub fn services(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let all = args.flag(&["--all"]);
    let json = args.flag(&["--json"]);
    let keep = args.flag(&["--keep"]);
    let no_wait = args.flag(&["--no-wait"]);
    let file = args.value("--file");
    let max_wait = args.value("--max-wait");
    let sudo_service_user = args.value("--sudo-service-user");
    let mut named = args.named()?;
    let sub_name = if named.is_empty() {
        "list".to_owned()
    } else {
        named.remove(0)
    };
    let sub = match sub_name.as_str() {
        "list" | "ls" => Sub::List,
        "start" | "launch" | "load" | "s" | "l" => Sub::Start,
        "stop" | "unload" | "terminate" | "term" | "t" | "u" => Sub::Stop,
        "restart" | "relaunch" | "reload" | "r" => Sub::Restart,
        "run" => Sub::Run,
        "kill" | "k" => Sub::Kill,
        "info" | "i" => Sub::Info,
        "cleanup" | "clean" | "cl" | "rm" => Sub::Cleanup,
        other => bail!(
            "Invalid usage: Unknown `fm services` subcommand: {other}\nUse one of: list, start, stop, restart, run, kill, info, cleanup"
        ),
    };
    if all && file.is_some() {
        bail!(
            "Invalid usage: Options --all and --file are mutually exclusive.\nUse --file with one formula name, or drop --file to use each formula's own service file"
        );
    }
    if max_wait.is_some() && no_wait {
        bail!(
            "Invalid usage: Options --max-wait and --no-wait are mutually exclusive.\nUse --max-wait=SECONDS to wait at most that long, or --no-wait to not wait"
        );
    }
    let max_wait = match max_wait {
        Some(text) => text.parse::<f64>().ok().filter(|value| *value >= 0.0).with_context(|| {
            format!(
                "Invalid usage: --max-wait={text} is not a number of seconds.\nUse a number such as --max-wait=30, or --max-wait=0 to wait without limit"
            )
        })?,
        None => 60.0,
    };
    let sys = System::from_env(&ctx.config)?;
    if sudo_service_user.is_some() {
        if !sys.root {
            bail!(
                "Invalid usage: `fm services --sudo-service-user` is supported only when running as root!\nRun the command as root, or drop --sudo-service-user to manage your own services"
            );
        }
        bail!(
            "`fm services --sudo-service-user` is not supported by ferment.\nUse `sudo brew services --sudo-service-user=USER` for services that run as another user"
        );
    }
    let options = Options {
        file: file.map(PathBuf::from),
        keep,
        no_wait,
        max_wait,
        verbose: ctx.verbose || args.verbose,
    };
    match sub {
        Sub::List => {
            if !named.is_empty() {
                bail!(
                    "Invalid usage: `fm services list` takes no formula names (got {}).\nRun `fm services list`, or `fm services info {}` for one service",
                    named.join(" "),
                    named[0]
                );
            }
            let found = available(ctx, &sys);
            list(&sys, found, json)
        }
        Sub::Cleanup => cleanup(ctx, &sys),
        _ => {
            if all && !named.is_empty() {
                ui::warn("Ignoring the named formulae because `--all` is set.");
            }
            let found = if all {
                available(ctx, &sys)
            } else {
                named
                    .iter()
                    .map(|name| resolve(ctx, &sys, name))
                    .collect::<Result<Vec<_>>>()?
            };
            let mut targets: Vec<Service<'_>> = found
                .into_iter()
                .map(|(name, spec)| Service::new(&sys, &name, spec))
                .collect();
            if all && matches!(sub, Sub::Start | Sub::Stop) {
                let jobs = sys.loaded_jobs();
                targets.retain(|service| {
                    let status = service.status(&jobs);
                    let wanted = (sub == Sub::Stop) == status.loaded;
                    wanted && (sys.root || service.owner(&status.label).as_deref() != Some("root"))
                });
            }
            if all && targets.is_empty() {
                return Ok(0);
            }
            if targets.is_empty() {
                bail!(
                    "Invalid usage: Formula(e) missing, please provide a formula name or use `--all`.\nExample: fm services {sub_name} redis"
                );
            }
            match sub {
                Sub::Start => start(&targets, &options)?,
                Sub::Stop => stop(&targets, &options)?,
                Sub::Restart => restart(&targets, &options)?,
                Sub::Run => run(&targets, &options)?,
                Sub::Kill => kill(&targets)?,
                Sub::Info => info(&targets, json, options.verbose)?,
                Sub::List | Sub::Cleanup => unreachable!("handled above"),
            }
            Ok(0)
        }
    }
}

/// `brew services list`: the table, or `--json`.
fn list(sys: &System, found: Vec<(String, Option<ServiceSpec>)>, json: bool) -> Result<u8> {
    if found.is_empty() {
        if std::io::stderr().is_terminal() {
            ui::warn(&format!("No services available to control with `{BIN}`"));
        }
        if json {
            ui::say(format_args!("[]"));
        }
        return Ok(0);
    }
    let jobs = sys.loaded_jobs();
    let rows: Vec<serde_json::Map<String, Value>> = found
        .into_iter()
        .map(|(name, spec)| {
            let service = Service::new(sys, &name, spec);
            service.to_json(&service.status(&jobs))
        })
        .collect();
    if json {
        let slim: Vec<Value> = rows
            .iter()
            .map(|row| {
                let mut map = serde_json::Map::new();
                for key in ["name", "status", "user", "file", "exit_code"] {
                    map.insert(key.into(), row.get(key).cloned().unwrap_or(Value::Null));
                }
                Value::Object(map)
            })
            .collect();
        ui::say(format_args!("{}", serde_json::to_string_pretty(&slim)?));
        return Ok(0);
    }
    let color = ui::stdout_color();
    let code = |code: &'static str| if color { code } else { "" };
    let (bold, reset) = (code("\x1b[1m"), code("\x1b[0m"));
    let home = sys.home.to_string_lossy().into_owned();
    struct Row {
        name: String,
        status: String,
        user: String,
        file: String,
    }
    let table: Vec<Row> = rows
        .iter()
        .map(|row| {
            let text = |key: &str| {
                row.get(key)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned()
            };
            let state = text("status");
            let status = match state.as_str() {
                "started" | "scheduled" => format!("{}{state}{reset}", code("\x1b[32m")),
                "stopped" | "none" => format!("{}{state}{reset}", code("\x1b[39m")),
                "error" => format!(
                    "{}error  {reset}{}",
                    code("\x1b[31m"),
                    row.get("exit_code")
                        .map(Value::to_string)
                        .unwrap_or_default()
                ),
                _ => format!("{}{state}{reset}", code("\x1b[33m")),
            };
            let loaded = row.get("loaded").and_then(Value::as_bool) == Some(true);
            let file = if loaded {
                text("file").replace(&home, "~")
            } else {
                String::new()
            };
            Row {
                name: text("name"),
                status,
                user: text("user"),
                file,
            }
        })
        .collect();
    let width =
        |values: &mut dyn Iterator<Item = usize>, min: usize| values.max().unwrap_or(0).max(min);
    let name_width = width(&mut table.iter().map(|row| row.name.chars().count()), 4);
    let status_width = width(&mut table.iter().map(|row| row.status.chars().count()), 15);
    let user_width = width(&mut table.iter().map(|row| row.user.chars().count()), 4);
    let header_status = status_width - 9;
    ui::say(format_args!(
        "{bold}{:<name_width$.name_width$} {:<header_status$.header_status$} {:<user_width$.user_width$} File{reset}",
        "Name", "Status", "User"
    ));
    for row in &table {
        ui::say(format_args!(
            "{:<name_width$.name_width$} {:<status_width$.status_width$} {:<user_width$.user_width$} {}",
            row.name, row.status, row.user, row.file
        ));
    }
    Ok(0)
}

/// `true`/`false`, or a coloured tick and cross on a terminal.
fn pretty_bool(value: bool) -> String {
    if !std::io::stdout().is_terminal() || !ui::emoji() {
        return value.to_string();
    }
    if value {
        "\x1b[1m\x1b[32m✔\x1b[0m\x1b[0m".to_owned()
    } else {
        "\x1b[1m\x1b[31m✘\x1b[0m\x1b[0m".to_owned()
    }
}

fn info(targets: &[Service<'_>], json: bool, verbose: bool) -> Result<()> {
    let jobs = targets[0].sys.loaded_jobs();
    let hashes: Vec<serde_json::Map<String, Value>> = targets
        .iter()
        .map(|service| {
            let mut status = service.status(&jobs);
            if status.loaded
                && let Some(printed) = service.print_status(&status.label)
            {
                status = printed;
            }
            service.to_json(&status)
        })
        .collect();
    if json {
        ui::say(format_args!("{}", serde_json::to_string_pretty(&hashes)?));
        return Ok(());
    }
    let color = ui::stdout_color();
    let (bold, reset) = if color {
        ("\x1b[1m", "\x1b[0m")
    } else {
        ("", "")
    };
    for hash in hashes {
        let text = |key: &str| match hash.get(key) {
            Some(Value::String(text)) => Some(text.clone()),
            Some(Value::Null) | None => None,
            Some(other) => Some(other.to_string()),
        };
        let flag = |key: &str| hash.get(key).and_then(Value::as_bool) == Some(true);
        let mut out = format!(
            "{bold}{}{reset} ({})\n",
            text("name").unwrap_or_default(),
            text("service_name").unwrap_or_default()
        );
        out += &format!("Running: {}\n", pretty_bool(flag("running")));
        out += &format!("Loaded: {}\n", pretty_bool(flag("loaded")));
        out += &format!("Schedulable: {}\n", pretty_bool(flag("schedulable")));
        if let Some(pid) = text("pid") {
            out += &format!("User: {}\n", text("user").unwrap_or_default());
            out += &format!("PID: {pid}\n");
        }
        if verbose {
            let file = text("file").unwrap_or_default();
            out += &format!("File: {file} {}\n", pretty_bool(!file.is_empty()));
            out += &format!("Registered at login: {}\n", pretty_bool(flag("registered")));
            for (label, key) in [
                ("Command", "command"),
                ("Working directory", "working_dir"),
                ("Root directory", "root_dir"),
                ("Log", "log_path"),
                ("Error log", "error_log_path"),
            ] {
                if let Some(value) = text(key) {
                    out += &format!("{label}: {value}\n");
                }
            }
            if let Some(interval) = text("interval") {
                out += &format!("Interval: {interval}s\n");
            }
            if let Some(cron) = hash.get("cron").filter(|cron| !cron.is_null()) {
                let fields: Vec<String> = cron
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(key, value)| format!("{key}: {value}"))
                    .collect();
                out += &format!("Cron: {{{}}}\n", fields.join(", "));
            }
        }
        ui::put(format_args!("{out}"));
    }
    Ok(())
}

/// Write `bytes` to `path` with mode 0644.
fn write_service_file(path: &Path, bytes: &[u8]) -> Result<()> {
    ferment_core::store::write_atomic(path, bytes)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o644))
        .with_context(|| format!("set the mode of {} to 0644", path.display()))
}

/// Unregister: remove the registered service (and timer) files, disabling
/// systemd units first.
fn remove_service_files(service: &Service<'_>, disabled_units: &[String]) -> Result<()> {
    let sys = service.sys;
    let mut files = service.destinations();
    if sys.manager == Manager::Systemd && service.timed() {
        files.extend(service.timer_destinations());
    }
    for file in files.iter().filter(|file| file.exists()) {
        let unit = file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if sys.manager == Manager::Systemd && !disabled_units.contains(&unit) {
            sys.change(&["disable", &unit], false)?;
        }
        std::fs::remove_file(file).with_context(|| {
            format!(
                "remove the service file {}. Check that you own {}",
                file.display(),
                sys.dest_dir().display()
            )
        })?;
    }
    Ok(())
}

/// Copy the generated (or given) service file into the user's service
/// directory.
fn install_service_file(service: &Service<'_>, file: Option<&Path>) -> Result<()> {
    let sys = service.sys;
    if !service.installed {
        bail!(
            "Formula `{}` is not installed.\nInstall it with `fm install {}` first",
            service.name,
            service.name
        );
    }
    let contents = match file {
        Some(file) => std::fs::read(file)
            .with_context(|| format!("read the service file {}", file.display()))?,
        None => service.contents()?.into_bytes(),
    };
    remove_service_files(service, &[])?;
    let dest_dir = sys.dest_dir();
    std::fs::create_dir_all(&dest_dir).with_context(|| format!("create {}", dest_dir.display()))?;
    write_service_file(&service.dest(), &contents)?;
    if sys.manager == Manager::Systemd {
        if service.timed() {
            write_service_file(
                &service.timer_destinations()[0],
                service.timer_contents()?.as_bytes(),
            )?;
        }
        must(sys, &["daemon-reload"])?;
    }
    Ok(())
}

/// Run a state-changing command and fail with brew's wording when it fails.
fn must(sys: &System, args: &[&str]) -> Result<()> {
    let code = sys.change(args, true)?;
    if code != 0 {
        let program = match sys.manager {
            Manager::Launchd => "launchctl",
            Manager::Systemd => "systemctl",
        };
        bail!(
            "Failure while executing; `{program} {}` exited with {code}.\nCheck the service file and its log, or stop the service with `{BIN} stop` before you try again",
            args.join(" ")
        );
    }
    Ok(())
}

/// brew's `report_service_running_or_loaded?`: print why nothing is done
/// for a service that is already running or loaded under another label.
fn already_running(service: &Service<'_>, jobs: &Jobs, running_status: &str) -> bool {
    let status = service.status(jobs);
    let running = status.pid.is_some();
    let own = service.service_name();
    let loaded_name = if running {
        Some(status.label.clone())
    } else {
        service
            .loaded_names(jobs)
            .into_iter()
            .find(|name| *name != own)
    };
    if let Some(loaded) = loaded_name.filter(|loaded| *loaded != own) {
        if service.generated() && service.service_names().contains(&loaded) {
            ui::say(format_args!(
                "Service `{}` is already loaded as `{loaded}`; a service label migration is pending. Use `{BIN} restart {}` to migrate to `{own}`.",
                service.name, service.name
            ));
        } else {
            let state = if running { running_status } else { "loaded" };
            ui::say(format_args!(
                "Service `{}` already {state} (label: {loaded}), use `{BIN} restart {}` to restart.",
                service.name, service.name
            ));
        }
        return true;
    }
    if running {
        ui::say(format_args!(
            "Service `{}` already {running_status}, use `{BIN} restart {}` to restart.",
            service.name, service.name
        ));
    }
    running
}

/// Load the service: `launchctl enable` + `bootstrap`, or `systemctl start`
/// (+ `enable`).
fn service_load(service: &Service<'_>, file: Option<&Path>, enable: bool) -> Result<()> {
    let sys = service.sys;
    let startup = service.spec.as_ref().is_some_and(|spec| spec.require_root);
    if sys.root && !startup {
        ui::warn(&format!(
            "`{}` must be run as non-root to start at user login.\nThe service will run as root unless configured otherwise.",
            service.name
        ));
    } else if !sys.root && startup {
        ui::warn(&format!(
            "`{}` must be run as root to start at system startup.",
            service.name
        ));
    }
    let make_dirs = || -> Result<()> {
        for dir in service
            .spec
            .as_ref()
            .map(ServiceSpec::path_dirs)
            .unwrap_or_default()
        {
            std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        }
        Ok(())
    };
    let mut loaded = service.service_name();
    match sys.manager {
        Manager::Launchd => {
            make_dirs()?;
            let domain = sys.domain_target();
            let load = |file: &Path| -> Result<String> {
                let label = plist_label(file).unwrap_or_else(|| service.service_name());
                if enable {
                    must(sys, &["enable", &format!("{domain}/{label}")])?;
                }
                must(sys, &["bootstrap", &domain, &file.to_string_lossy()])?;
                Ok(label)
            };
            let source = service.source_file();
            let generated = if file.is_none() && !enable && service.generated() {
                let contents = service.contents()?;
                (std::fs::read_to_string(&source).ok().as_deref() != Some(contents.as_str()))
                    .then_some(contents)
            } else {
                None
            };
            if let Some(contents) = generated {
                let temp = tempfile::Builder::new()
                    .prefix(&service.service_name())
                    .suffix(".plist")
                    .tempfile()
                    .context("create a temporary service file")?;
                std::fs::write(temp.path(), contents)
                    .with_context(|| format!("write {}", temp.path().display()))?;
                loaded = load(temp.path())?;
            } else {
                let file = match file {
                    Some(file) => file.to_path_buf(),
                    None if enable => service.dest(),
                    None => source,
                };
                loaded = load(&file)?;
            }
        }
        Manager::Systemd => {
            if !service.dest().exists() {
                install_service_file(service, file)?;
            }
            make_dirs()?;
            let name = service.service_name();
            must(sys, &["start", &name])?;
            if service.timed() {
                let timer = format!("{name}.timer");
                must(sys, &["start", &timer])?;
                if enable {
                    must(sys, &["enable", &timer])?;
                }
            } else if enable {
                must(sys, &["enable", &name])?;
            }
        }
    }
    let verb = if enable { "started" } else { "ran" };
    ui::ohai(&format!(
        "Successfully {verb} `{}` (label: {loaded})",
        service.name
    ));
    Ok(())
}

fn check_file(file: Option<&Path>) -> Result<()> {
    if let Some(file) = file
        && !file.exists()
    {
        bail!(
            "Invalid usage: Provided service file does not exist: {}\nPass an existing .plist or .service file with --file=PATH",
            file.display()
        );
    }
    Ok(())
}

fn start(targets: &[Service<'_>], options: &Options) -> Result<()> {
    check_file(options.file.as_deref())?;
    for service in targets {
        let sys = service.sys;
        if already_running(service, &sys.loaded_jobs(), "started") {
            continue;
        }
        if !service.installed {
            bail!(
                "Formula `{}` is not installed.\nInstall it with `fm install {}`, then run `{BIN} start {}`",
                service.name,
                service.name,
                service.name
            );
        }
        // A keg that ships some other property list (older formulae).
        let file = options.file.clone().or_else(|| {
            if service.generated()
                || service.source_file().exists()
                || sys.manager != Manager::Launchd
            {
                return None;
            }
            let entries = std::fs::read_dir(&service.prefix).ok()?;
            let mut plists: Vec<PathBuf> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| path.extension().is_some_and(|ext| ext == "plist"))
                .collect();
            plists.sort();
            plists.into_iter().next()
        });
        install_service_file(service, file.as_deref())?;
        if file.is_none() && options.verbose {
            ui::ohai(&format!("Generated service file for {}:", service.name));
            let text = std::fs::read_to_string(service.dest()).unwrap_or_default();
            ui::say(format_args!("   {}", text.replace('\n', "\n   ")));
            ui::say(format_args!(""));
        }
        service_load(service, None, true)?;
    }
    Ok(())
}

fn run(targets: &[Service<'_>], options: &Options) -> Result<()> {
    check_file(options.file.as_deref())?;
    for service in targets {
        if already_running(service, &service.sys.loaded_jobs(), "running") {
            continue;
        }
        if service.sys.root {
            ui::say(format_args!(
                "Service `{}` cannot be run (but can be started) as root.",
                service.name
            ));
            continue;
        }
        service_load(service, options.file.as_deref(), false)?;
    }
    Ok(())
}

fn stop(targets: &[Service<'_>], options: &Options) -> Result<()> {
    for service in targets {
        let sys = service.sys;
        let jobs = sys.loaded_jobs();
        let status = service.status(&jobs);
        let loaded = match sys.manager {
            Manager::Launchd => status.loaded,
            Manager::Systemd => !service.loaded_names(&jobs).is_empty(),
        };
        let running = !loaded && status.pid.is_some();
        if !loaded && !running {
            if !options.keep {
                remove_service_files(service, &[])?;
            }
            if service.file_present() {
                let sudo = if sys.root { "" } else { "sudo " };
                bail!(
                    "Service `{}` is started as `{}`. Try:\n  {sudo}{BIN} stop {}",
                    service.name,
                    service.owner(&status.label).unwrap_or_default(),
                    service.name
                );
            }
            let domain = sys.domain_target();
            let mut stopped = None;
            if sys.manager == Manager::Launchd {
                for name in service.service_names() {
                    if sys.change(&["bootout", &format!("{domain}/{name}")], false)? == 0 {
                        stopped = Some(name);
                        break;
                    }
                }
            }
            match stopped {
                Some(name) => ui::ohai(&format!(
                    "Successfully stopped `{}` (label: {name})",
                    service.name
                )),
                None => ui::warn(&format!("Service `{}` is not started.", service.name)),
            }
            continue;
        }
        let mut names = service.loaded_names(&jobs);
        if names.is_empty() && running {
            names = vec![status.label.clone()];
        }
        if options.no_wait {
            ui::say(format_args!("Stopping `{}`...", service.name));
        } else {
            ui::say(format_args!(
                "Stopping `{}`... (might take a while)",
                service.name
            ));
        }
        let mut results = Vec::new();
        let mut disabled_units = Vec::new();
        let loaded_now = |label: &str| sys.loaded_jobs().labels.contains_key(label);
        match sys.manager {
            Manager::Systemd => {
                for name in &names {
                    let mut units = vec![name.clone()];
                    if service.timed() {
                        units.insert(0, format!("{name}.timer"));
                    }
                    for unit in units {
                        let mut args: Vec<&str> = Vec::new();
                        if options.no_wait {
                            args.push("--no-block");
                        }
                        if options.keep {
                            args.push("stop");
                        } else {
                            args.extend(["disable", "--now"]);
                        }
                        args.push(&unit);
                        let ok = sys.change(&args, false)? == 0;
                        results.push(ok);
                        if ok && !options.keep {
                            disabled_units.push(if unit == *name {
                                format!("{name}.service")
                            } else {
                                unit.clone()
                            });
                        }
                    }
                }
            }
            Manager::Launchd => {
                for name in &names {
                    for domain in sys.candidate_domains() {
                        if !loaded_now(name) {
                            break;
                        }
                        let target = format!("{domain}/{name}");
                        let mut code = sys.change(&["bootout", &target], false)?;
                        if !options.no_wait && !sys.dry_run {
                            let mut slept = 0.0;
                            while code != ESRCH
                                && code != DOMAIN_ACTION_NOT_SUPPORTED
                                && (code == EINPROGRESS || loaded_now(name))
                                && (options.max_wait == 0.0 || slept < options.max_wait)
                            {
                                std::thread::sleep(Duration::from_secs(1));
                                slept += 1.0;
                                code = sys.change(&["bootout", &target], false)?;
                            }
                        }
                        if loaded_now(name) {
                            sys.change(&["stop", name], false)?;
                        }
                    }
                }
            }
        }
        let still_loaded = match sys.manager {
            Manager::Systemd
                if options.no_wait && !results.is_empty() && results.iter().all(|ok| *ok) =>
            {
                false
            }
            Manager::Systemd => {
                let jobs = sys.loaded_jobs();
                !service.loaded_names(&jobs).is_empty() || service.status(&jobs).pid.is_some()
            }
            Manager::Launchd => names.iter().any(|name| loaded_now(name)),
        };
        if !options.keep && !still_loaded {
            remove_service_files(service, &disabled_units)?;
            if sys.manager == Manager::Systemd {
                must(sys, &["daemon-reload"])?;
            }
        }
        let labels = if names.is_empty() {
            service.service_names()
        } else {
            names
        };
        if still_loaded {
            ui::warn(&format!(
                "Unable to stop `{}` (label: {})",
                service.name,
                labels.join(", ")
            ));
        } else {
            ui::ohai(&format!(
                "Successfully stopped `{}` (label: {})",
                service.name,
                labels.join(", ")
            ));
        }
    }
    Ok(())
}

fn restart(targets: &[Service<'_>], options: &Options) -> Result<()> {
    let mut ran = Vec::new();
    let mut started = Vec::new();
    for (at, service) in targets.iter().enumerate() {
        let loaded = service.status(&service.sys.loaded_jobs()).loaded;
        if loaded && !service.file_present() {
            ran.push(at);
        } else {
            started.push(at);
        }
        if loaded {
            let stop_options = Options {
                file: None,
                keep: false,
                no_wait: false,
                max_wait: options.max_wait,
                verbose: options.verbose,
            };
            stop(std::slice::from_ref(service), &stop_options)?;
        }
    }
    let pick = |indices: &[usize]| -> Vec<&Service<'_>> {
        indices.iter().map(|at| &targets[*at]).collect()
    };
    for service in pick(&ran) {
        run(std::slice::from_ref(service), options)?;
    }
    for service in pick(&started) {
        start(std::slice::from_ref(service), options)?;
    }
    Ok(())
}

fn kill(targets: &[Service<'_>]) -> Result<()> {
    for service in targets {
        let sys = service.sys;
        let jobs = sys.loaded_jobs();
        let status = service.status(&jobs);
        if status.pid.is_none() {
            ui::say(format_args!("Service `{}` is not started.", service.name));
            continue;
        }
        if service.keeps_alive() {
            ui::say(format_args!(
                "Service `{}` is set to automatically restart and can't be killed.",
                service.name
            ));
            continue;
        }
        ui::say(format_args!(
            "Killing `{}`... (might take a while)",
            service.name
        ));
        let mut names = service.loaded_names(&jobs);
        if names.is_empty() {
            names = vec![status.label.clone()];
        }
        for name in &names {
            sys.change(&["stop", name], false)?;
        }
        if service.status(&sys.loaded_jobs()).pid.is_some() {
            ui::warn(&format!(
                "Unable to kill `{}` (label: {})",
                service.name,
                names.join(", ")
            ));
        } else {
            ui::ohai(&format!(
                "Successfully killed `{}` (label: {})",
                service.name,
                names.join(", ")
            ));
        }
    }
    Ok(())
}

/// Stop loaded Homebrew services whose registered file is gone, then remove
/// registered files of services that are not loaded.
fn cleanup(ctx: &mut Ctx, sys: &System) -> Result<u8> {
    let jobs = sys.loaded_jobs();
    let mut cleaned = 0;
    let mut orphans = Vec::new();
    for (label, formula) in jobs.brew_labels() {
        let known = sys.paths.cellar.join(&formula).is_dir()
            || cached_index(ctx).is_some_and(|index| index.formula_id(&formula).is_some());
        if !known {
            ui::warn(&format!(
                "Service {label} not managed by `{BIN}` => skipping"
            ));
            continue;
        }
        let config = ctx.config.clone();
        let spec = spec_for(cached_index(ctx), &config, sys, &formula);
        orphans.push((label, formula, spec));
    }
    let mut to_kill = Vec::new();
    for (label, formula, spec) in orphans {
        let mut service = Service::new(sys, &formula, spec);
        service.label = Some(label);
        if !service.dest().is_file() {
            cleaned += 1;
            to_kill.push(service);
        }
    }
    kill(&to_kill)?;
    let jobs = sys.loaded_jobs();
    let dir = sys.dest_dir();
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    files.sort();
    for file in files {
        let Some(base) = file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
        else {
            continue;
        };
        let lower = base.to_ascii_lowercase();
        let Some(stem_len) = [".plist", ".service", ".timer"]
            .iter()
            .find_map(|ext| lower.ends_with(ext).then(|| base.len() - ext.len()))
        else {
            continue;
        };
        if !(base.starts_with("homebrew.") || base.starts_with("sh.brew.")) {
            continue;
        }
        let is_plist = lower.ends_with(".plist");
        let label = if is_plist { plist_label(&file) } else { None };
        let name = label.clone().unwrap_or_else(|| base[..stem_len].to_owned());
        if jobs.labels.contains_key(&name) {
            continue;
        }
        if sys.manager == Manager::Systemd
            && !is_plist
            && sys.query(&["status", &format!("{name}.timer")]).1
        {
            continue;
        }
        ui::say(format_args!(
            "Removing unused service file: {}",
            file.display()
        ));
        std::fs::remove_file(&file).with_context(|| format!("remove {}", file.display()))?;
        cleaned += 1;
    }
    if cleaned == 0 {
        let kind = if sys.root { "root" } else { "user-space" };
        ui::say(format_args!("All {kind} services OK, nothing cleaned..."));
    }
    Ok(0)
}
