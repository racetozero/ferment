//! Command dispatch. Each command lives in its own file and has the signature
//! `fn(&mut Ctx, &mut Args) -> Result<u8>`, returning the process exit code.

use crate::args::Args;
use anyhow::{Context as _, Result, bail};
use ferment_core::config::Config;
use ferment_core::index::Index;

mod bundle;
mod cask;
mod deps;
mod dev;
mod doctor;
mod exec;
mod help;
mod info;
mod install;
mod link;
mod list;
mod maintenance;
mod misc;
mod outdated;
mod paths;
mod search;
mod self_update;
mod services;
mod setup;
mod skill;
mod tap;
mod uninstall;
mod vulns;

const DOCS_URL: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "/blob/main/README.md");

/// State shared by every command. The package index is opened lazily so
/// commands that never need it (such as `--prefix` or `list`) never read it.
pub struct Ctx {
    pub config: Config,
    pub verbose: bool,
    pub debug: bool,
    pub quiet: bool,
    index: Option<Index>,
}

impl Ctx {
    pub fn new(args: &Args) -> Ctx {
        Ctx {
            config: Config::from_env(),
            verbose: args.verbose,
            debug: args.debug,
            quiet: args.quiet,
            index: None,
        }
    }

    /// The package index, opened on first use.
    pub fn index(&mut self) -> Result<&Index> {
        if self.index.is_none() {
            self.index = Some(ferment_core::store::open_index(&self.config)?);
        }
        Ok(self.index.as_ref().expect("index was just opened"))
    }

    /// Drop the cached index so the next `index()` call reads a fresh one
    /// (after `update`).
    pub fn reload_index(&mut self) {
        self.index = None;
    }
}

type Command = fn(&mut Ctx, &mut Args) -> Result<u8>;

/// Every command name and alias, mapped to its implementation.
const COMMANDS: &[(&str, Command)] = &[
    ("--prefix", paths::prefix),
    ("--cellar", paths::cellar),
    ("--cache", paths::cache),
    ("--caskroom", paths::caskroom),
    ("--repository", paths::repository),
    ("--repo", paths::repository),
    ("--taps", paths::taps),
    ("--env", paths::env),
    ("environment", paths::env),
    ("--version", paths::version),
    ("-v", paths::version),
    ("config", paths::config),
    ("--config", paths::config),
    ("shellenv", paths::shellenv),
    ("commands", paths::commands),
    ("formulae", paths::formulae),
    ("casks", paths::casks),
    ("info", info::info),
    ("abv", info::info),
    ("desc", info::desc),
    ("home", info::home),
    ("homepage", info::home),
    ("search", search::search),
    ("-S", search::search),
    ("deps", deps::deps),
    ("uses", deps::uses),
    ("leaves", deps::leaves),
    ("missing", deps::missing),
    ("list", list::list),
    ("ls", list::list),
    ("outdated", outdated::outdated),
    ("install", install::install),
    ("instal", install::install),
    ("reinstall", install::reinstall),
    ("upgrade", install::upgrade),
    ("fetch", install::fetch),
    ("uninstall", uninstall::uninstall),
    ("uninstal", uninstall::uninstall),
    ("rm", uninstall::uninstall),
    ("remove", uninstall::uninstall),
    ("autoremove", uninstall::autoremove),
    ("link", link::link),
    ("ln", link::link),
    ("unlink", link::unlink),
    ("pin", link::pin),
    ("unpin", link::unpin),
    ("update", maintenance::update),
    ("up", maintenance::update),
    ("update-if-needed", maintenance::update_if_needed),
    ("cleanup", maintenance::cleanup),
    ("gc", setup::gc),
    ("reset", setup::reset),
    ("init", setup::init),
    ("install-alias", setup::install_alias),
    ("postinstall", install::postinstall),
    ("bundle", bundle::bundle),
    ("tap", tap::tap),
    ("untap", tap::untap),
    ("trust", tap::trust),
    ("cat", dev::cat),
    ("formula", dev::formula),
    ("options", dev::options),
    ("edit", dev::edit),
    ("log", dev::log),
    ("command", dev::command),
    ("exec", exec::exec),
    ("x", exec::exec),
    ("run", exec::run),
    ("completions", dev::completions),
    ("completion", dev::completion),
    ("man", dev::man),
    ("untrust", tap::untrust),
    ("tap-info", tap::tap_info),
    ("self-update", self_update::self_update),
    ("skill", skill::skill),
    ("tui", crate::tui::tui),
    ("selfupdate", self_update::self_update),
    ("post_install", install::postinstall),
    ("services", services::services),
    ("vulns", vulns::vulns),
    ("doctor", doctor::doctor),
    ("dr", doctor::doctor),
    ("tab", misc::tab),
    ("which-formula", misc::which_formula),
    ("analytics", misc::analytics),
    ("docs", misc::docs),
];

pub fn command_names() -> impl Iterator<Item = &'static str> {
    COMMANDS.iter().map(|(name, _)| *name)
}

/// brew commands that ferment does not implement yet (ExecPlan fm-0012).
const PLANNED: &[&str] = &[
    "alias",
    "audit",
    "bottle",
    "bump",
    "bump-cask-pr",
    "bump-formula-pr",
    "bump-revision",
    "bump-unversioned-casks",
    "bump-compatibility-version",
    "command-not-found-init",
    "contributions",
    "create",
    "developer",
    "extract",
    "find-appcast",
    "generate-cask-token",
    "generate-man-completions",
    "generate-zap",
    "gist-logs",
    "lc",
    "linkage",
    "livecheck",
    "mcp-server",
    "migrate",
    "nodenv-sync",
    "pyenv-sync",
    "rbenv-sync",
    "readall",
    "sandbox-exec",
    "setup",
    "sh",
    "source",
    "tap-new",
    "tc",
    "test",
    "unalias",
    "unbottled",
    "unpack",
    "update-perl-resources",
    "update-python-resources",
    "update-reset",
    "verify",
    "version-install",
    "which-update",
    "as-brew-user",
    "as-console-user",
    "benchmark",
    "lgtm",
];

/// Homebrew's tooling for its own Ruby code; ferment has no Ruby.
const RUBY_TOOLING: &[&str] = &[
    "irb",
    "ruby",
    "rubocop",
    "typecheck",
    "style",
    "tests",
    "vendor-gems",
    "install-bundler-gems",
    "setup-ruby",
    "prof",
    "debugger",
    "rubydoc",
    "update-test",
    "test-bot",
];

/// An external command: `fm-<name>` or `brew-<name>` on `PATH`, or an
/// executable `cmd/brew-<name>` in a tapped tap, as brew finds them.
pub(crate) fn external_command(
    config: &ferment_core::config::Config,
    name: &str,
) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt as _;
    let executable = |path: &std::path::Path| {
        std::fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
    };
    let names = [format!("fm-{name}"), format!("brew-{name}")];
    let path_dirs: Vec<std::path::PathBuf> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    let tap_dirs: Vec<std::path::PathBuf> = ferment_core::tap::installed_taps(&config.paths)
        .iter()
        .map(|tap| tap.path(&config.paths).join("cmd"))
        .collect();
    path_dirs
        .iter()
        .chain(&tap_dirs)
        .flat_map(|dir| names.iter().map(move |file| dir.join(file)))
        .find(|candidate| executable(candidate))
}

pub fn dispatch(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    if args.command.is_empty() {
        print!("{}", paths::USAGE);
        return Ok(u8::from(!args.help));
    }
    if args.command == "help" {
        let topic = args.named()?.into_iter().next().unwrap_or_default();
        ferment_core::ui::put(format_args!("{}\n", help::text(&topic).trim_end()));
        return Ok(0);
    }
    let started = std::time::Instant::now();
    let Some((_, run)) = COMMANDS.iter().find(|(name, _)| *name == args.command) else {
        if let Some(program) = external_command(&ctx.config, &args.command) {
            let paths = &ctx.config.paths;
            // A command from a tap is tap code: it needs trust, like the
            // tap's formulae (`fm trust --command user/repo/<name>`).
            if let Some(tap) = ferment_core::tap::installed_taps(paths)
                .into_iter()
                .find(|tap| program.starts_with(tap.path(paths)))
            {
                ferment_core::trust::require(
                    paths,
                    ferment_core::trust::Kind::Command,
                    &tap,
                    &args.command,
                )?;
            }
            // The arguments after the command name, also after global flags
            // such as `fm -d mycmd x`.
            let rest = std::env::args_os()
                .skip(1)
                .skip_while(|arg| arg.to_str() != Some(args.command.as_str()))
                .skip(1);
            // brew's environment for external commands.
            let ourselves = std::env::current_exe().unwrap_or_else(|_| "fm".into());
            let status = std::process::Command::new(&program)
                .args(rest)
                .env("HOMEBREW_PREFIX", &paths.prefix)
                .env("HOMEBREW_CELLAR", &paths.cellar)
                .env("HOMEBREW_REPOSITORY", &paths.repository)
                .env("HOMEBREW_LIBRARY", paths.repository.join("Library"))
                .env("HOMEBREW_CACHE", &paths.cache)
                .env("HOMEBREW_BREW_FILE", &ourselves)
                .status()
                .with_context(|| format!("run the external command {}", program.display()))?;
            return Ok(status.code().map_or(1, |code| code.clamp(0, 255) as u8));
        }
        if RUBY_TOOLING.contains(&args.command.as_str()) {
            bail!(
                "`fm {}` is Homebrew's tooling for its own Ruby code, and ferment has no Ruby, so it does not exist in ferment. Run `fm commands` to list the commands ferment supports",
                args.command
            );
        }
        if PLANNED.contains(&args.command.as_str()) {
            bail!(
                "`fm {}` is not implemented in this version of ferment yet. Update with `fm self-update`; run `fm commands` to list the commands it supports now",
                args.command
            );
        }
        bail!(
            "Invalid usage: Unknown command: fm {}\nRun `fm commands` to list the commands ferment supports",
            args.command
        );
    };
    // `fm upgrade --help` must print help, never upgrade.
    if args.help {
        ferment_core::ui::put(format_args!("{}\n", help::text(&args.command).trim_end()));
        return Ok(0);
    }
    let result = run(ctx, args);
    if ctx.debug {
        eprintln!(
            "==> fm {} finished in {:.1?}",
            args.command,
            started.elapsed()
        );
    }
    result
}
