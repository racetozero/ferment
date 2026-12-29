//! `fm tui`: search and install packages, and upgrade, uninstall, pin and
//! unpin installed ones, in a terminal interface.
//!
//! Every change runs the real command (`fm install`, `fm upgrade`, ...) with
//! the terminal handed back, so its rules, prompts and output are the same
//! as on the command line.

mod app;
mod view;

use crate::args::Args;
use crate::cmd::Ctx;
use anyhow::{Context as _, Result, bail};
use app::{App, Effect, Installed, Package};
use crossterm::event::{self, Event, KeyEventKind};
use ferment_core::query::installed::{InstalledCask, racks};
use ferment_core::{cellar, outdated, ui};
use std::io::IsTerminal as _;

pub fn tui(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    args.named()?;
    if ui::mode() == ui::Mode::Agent {
        return Err(crate::agent::Failure {
            code: crate::agent::Code::Invalid,
            message: "`fm tui` is interactive, and agent mode never is.\nUse the commands, such as `fm search --agent TEXT`".into(),
        }
        .into());
    }
    if !std::io::stdout().is_terminal() || !std::io::stdin().is_terminal() {
        bail!(
            "`fm tui` needs a terminal, but standard input or output is not one.\nRun it in a terminal, or use `fm search` and `fm install`"
        );
    }
    let catalog = catalog(ctx)?;
    let mut app = App::new(catalog, installed(ctx));
    let mut terminal = ratatui::init();
    let result = (|| -> Result<()> {
        loop {
            terminal.draw(|frame| view::draw(frame, &app))?;
            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }
            match app.update(key) {
                Effect::None => {}
                Effect::Quit => return Ok(()),
                Effect::Reload => {
                    ctx.reload_index();
                    app.set_installed(installed(ctx));
                    app.status = "Reloaded.".to_owned();
                }
                Effect::Run(command) => {
                    ratatui::restore();
                    app.status = run(&command);
                    terminal = ratatui::init();
                    ctx.reload_index();
                    app.set_installed(installed(ctx));
                }
            }
        }
    })();
    ratatui::restore();
    result.map(|()| 0)
}

/// Run `fm <command>` on the plain terminal, then wait for Enter so the
/// output can be read. Returns the status line.
fn run(command: &[String]) -> String {
    let shown = format!("fm {}", command.join(" "));
    ui::ohai(&shown);
    let status = std::env::current_exe()
        .context("find the fm executable")
        .and_then(|exe| {
            std::process::Command::new(exe)
                .args(command)
                .status()
                .with_context(|| format!("run {shown}"))
        });
    let line = match status {
        Ok(status) if status.success() => format!("Done: {shown}"),
        Ok(status) => format!("Failed ({status}): {shown}. Its output is above."),
        Err(error) => format!("{error:#}"),
    };
    eprint!("\n{line}\nPress Enter to return to fm tui. ");
    let _ = std::io::stdin().read_line(&mut String::new());
    line
}

/// Every formula and cask of the package index.
fn catalog(ctx: &mut Ctx) -> Result<Vec<Package>> {
    let index = ctx
        .index()
        .context("read the package index. Run `fm update` first")?;
    let formulae = (0..index.formula_count()).map(|id| Package {
        name: index.formula_name(id).to_owned(),
        cask: false,
        version: index.formula_version(id).to_owned(),
        desc: index.formula_desc(id).to_owned(),
    });
    let casks = (0..index.cask_count()).map(|id| Package {
        name: index.cask_token(id).to_owned(),
        cask: true,
        version: index.cask_version(id).to_owned(),
        desc: index.cask_desc(id).to_owned(),
    });
    Ok(formulae.chain(casks).collect())
}

/// The installed formulae and casks, with the newer version of outdated
/// ones (as `fm outdated` reports them).
fn installed(ctx: &mut Ctx) -> Vec<Installed> {
    let paths = ctx.config.paths.clone();
    let index = ctx.index().ok();
    let mut out: Vec<Installed> = racks(&paths)
        .into_iter()
        .map(|rack| {
            let latest = index
                .and_then(|index| Some((index, index.formula_id(&rack.name)?)))
                .filter(|_| rack.tap().is_none())
                .and_then(|(index, id)| outdated::formula(index, &rack, id))
                .map(|entry| entry.current_version);
            Installed {
                name: rack.full_name(),
                cask: false,
                version: rack.current().version.clone(),
                latest,
                pinned: rack.pinned.is_some(),
            }
        })
        .collect();
    out.extend(
        cellar::installed_casks(&paths)
            .into_iter()
            .filter_map(|token| InstalledCask::read(&paths, &token))
            .map(|cask| {
                let latest = index
                    .and_then(|index| Some((index, index.cask_id(&cask.token)?)))
                    .and_then(|(index, id)| {
                        outdated::cask(index, &cask, id, outdated::Greedy::default())
                    })
                    .map(|entry| entry.current_version);
                Installed {
                    name: cask.token.clone(),
                    cask: true,
                    version: cask.version.clone(),
                    latest,
                    pinned: cask.pinned.is_some(),
                }
            }),
    );
    out.sort_by(|a, b| {
        b.latest
            .is_some()
            .cmp(&a.latest.is_some())
            .then(a.name.cmp(&b.name))
    });
    out
}
