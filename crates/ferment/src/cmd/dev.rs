//! Developer commands that read formula and cask sources: `cat`, `formula`
//! and `options`.

use super::Ctx;
use crate::args::Args;
use anyhow::{Result, anyhow, bail};
use ferment_core::query::names::{self, Only, Package};
use std::io::Write as _;
use std::path::PathBuf;

/// The Ruby file of `name`: a tap's file for `user/repo/name`, else the
/// homebrew/core or homebrew/cask source (`ferment_core::source`).
fn source_path(ctx: &mut Ctx, name: &str, only: Only) -> Result<PathBuf> {
    let config = ctx.config.clone();
    if let Some((tap, item)) =
        ferment_core::tap::split_full_name(name).filter(|(tap, _)| !tap.is_official())
    {
        let formula = (only != Only::Cask)
            .then(|| ferment_core::tap::find_formula_file(&config.paths, &tap, &item))
            .flatten();
        let cask = (only != Only::Formula)
            .then(|| ferment_core::tap::find_cask_file(&config.paths, &tap, &item))
            .flatten();
        return formula.or(cask).ok_or_else(|| {
            anyhow!(
                "{name}'s source doesn't exist on disk. Check the name, or tap {} with `fm tap {}`",
                tap.full(),
                tap.full()
            )
        });
    }
    let index = ctx.index()?;
    match names::resolve(index, &config.paths, name, only).map_err(anyhow::Error::msg)? {
        Package::Formula(id) => ferment_core::source::core_formula(&config, index, id),
        Package::Cask(id) => ferment_core::source::core_cask(&config, index, id),
        Package::Installed { full_name, .. } => {
            let (tap, item) = ferment_core::tap::split_full_name(&full_name)
                .ok_or_else(|| anyhow!("{full_name} is not a tap formula name"))?;
            ferment_core::tap::find_formula_file(&config.paths, &tap, &item).ok_or_else(|| {
                anyhow!(
                    "{full_name}'s source doesn't exist on disk. Tap {} again with `fm tap {}`",
                    tap.full(),
                    tap.full()
                )
            })
        }
    }
}

fn only(args: &mut Args) -> Result<Only> {
    Only::from_flags(
        args.flag(&["--formula", "--formulae"]),
        args.flag(&["--cask", "--casks"]),
    )
    .map_err(anyhow::Error::msg)
}

/// `cat [--formula|--cask] name...`: print the Ruby source.
pub fn cat(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let only = only(args)?;
    let named = args.named()?;
    if named.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 formula or cask argument.\nExample: fm cat wget"
        );
    }
    let mut out = std::io::stdout().lock();
    for name in &named {
        let path = source_path(ctx, name, only)?;
        out.write_all(&std::fs::read(&path)?)?;
    }
    Ok(0)
}

/// `formula name...`: print the path of each formula's Ruby file.
pub fn formula(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let named = args.named()?;
    if named.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 formula argument.\nExample: fm formula wget"
        );
    }
    for name in &named {
        println!("{}", source_path(ctx, name, Only::Formula)?.display());
    }
    Ok(0)
}

/// `options [--compact] [--installed] [formula...]`: brew's option listing.
pub fn options(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let compact = args.flag(&["--compact"]);
    let installed = args.flag(&["--installed"]);
    let mut named = args.named()?;
    let config = ctx.config.clone();
    if named.is_empty() {
        named = if installed {
            ferment_core::query::installed::racks(&config.paths)
                .iter()
                .map(|rack| rack.full_name())
                .collect()
        } else {
            // Core formulae have no options; tap formulae may.
            ferment_core::tap::installed_taps(&config.paths)
                .iter()
                .filter(|tap| !tap.is_official())
                .flat_map(|tap| {
                    ferment_core::tap::formula_names(&config.paths, tap)
                        .into_iter()
                        .map(move |name| format!("{}/{name}", tap.full()))
                })
                .collect()
        };
        named.sort();
    }
    let many = named.len() > 1;
    for name in &named {
        let (full_name, mut options, head) = if ferment_core::tap::split_full_name(name)
            .is_some_and(|(tap, _)| !tap.is_official())
        {
            let formula = ferment_core::tap::load_formula(&config, name, true)?;
            let options: Vec<(String, String)> = formula
                .record
                .get("options")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .map(|option| {
                    let text = |key: &str| {
                        option
                            .get(key)
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_owned()
                    };
                    (text("option"), text("description"))
                })
                .collect();
            let head = formula.record.get("head_url_args").is_some();
            (name.clone(), options, head)
        } else {
            let index = ctx.index()?;
            let id = index.resolve_formula(name).ok_or_else(|| {
                anyhow!("No available formula with the name \"{name}\".\nSearch for it with `fm search {name}`")
            })?;
            let record = index.formula_record(id)?;
            (
                index.formula_name(id).to_owned(),
                Vec::new(),
                !record.head_url_args.is_empty(),
            )
        };
        if options.is_empty() {
            continue;
        }
        options.sort();
        if compact {
            let flags: Vec<&str> = options.iter().map(|(flag, _)| flag.as_str()).collect();
            println!("{}", flags.join(" "));
            continue;
        }
        if many {
            println!("{full_name}");
        }
        for (flag, description) in &options {
            println!("{flag}\n\t{description}");
        }
        if head {
            println!("--HEAD\n\tInstall HEAD version");
        }
        println!();
    }
    Ok(0)
}

/// brew's `Utils::Editor.command`: `HOMEBREW_EDITOR`, `EDITOR`, `VISUAL`,
/// else the first of brew's list on `PATH` (with brew's warning), else vim.
fn editor() -> String {
    for key in ["HOMEBREW_EDITOR", "EDITOR", "VISUAL"] {
        if let Ok(value) = std::env::var(key)
            && !value.trim().is_empty()
        {
            return value;
        }
    }
    let on_path = |name: &str| {
        std::env::var_os("PATH")
            .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join(name).is_file()))
    };
    let editor = [
        "code",
        "codium",
        "cursor",
        "code-insiders",
        "subl",
        "mate",
        "bbedit",
        "vim",
    ]
    .into_iter()
    .find(|name| on_path(name))
    .unwrap_or("vim");
    ferment_core::ui::warn(&format!(
        "Using {editor} because no editor was set in the environment.\nThis may change in the future, so we recommend setting `$EDITOR`\nor `$HOMEBREW_EDITOR` to your preferred text editor."
    ));
    editor.to_owned()
}

/// The checked-out file of `name` for editing: tap files as they are; core
/// formulae and casks need the official tap checked out (brew taps it then).
fn editable_path(ctx: &mut Ctx, name: &str, only: Only) -> Result<PathBuf> {
    let config = ctx.config.clone();
    if ferment_core::tap::split_full_name(name).is_some_and(|(tap, _)| !tap.is_official()) {
        return source_path(ctx, name, only);
    }
    let bare = name
        .trim_start_matches("homebrew/core/")
        .trim_start_matches("homebrew/cask/");
    let index = ctx.index()?;
    let (repo, relative) =
        match names::resolve(index, &config.paths, bare, only).map_err(anyhow::Error::msg)? {
            Package::Formula(id) => {
                let name = index.formula_name(id);
                let shard = if name.starts_with("lib") {
                    "lib".to_owned()
                } else {
                    name[..1].to_owned()
                };
                ("core", format!("Formula/{shard}/{name}.rb"))
            }
            Package::Cask(id) => {
                let record = index.cask_record(id)?;
                let token = index.cask_token(id);
                let path = record
                    .ruby_source_path
                    .unwrap_or_else(|| format!("Casks/{}/{token}.rb", &token[..1]));
                ("cask", path)
            }
            Package::Installed { .. } => return source_path(ctx, name, only),
        };
    let tap = ferment_core::tap::TapName {
        user: "homebrew".into(),
        repo: repo.into(),
    };
    ferment_core::tap::tap_with(&config.paths, &tap, None, ctx.quiet, true)?;
    Ok(tap.path(&config.paths).join(relative))
}

/// `edit [--formula|--cask] [--print-path] [name...]`.
pub fn edit(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let only = only(args)?;
    let print_path = args.flag(&["--print-path"]);
    if !print_path && ferment_core::ui::mode() == ferment_core::ui::Mode::Agent {
        return Err(crate::agent::Failure {
            code: crate::agent::Code::Invalid,
            message: "`fm edit` opens an editor, and agent mode never waits for a person.\nRun `fm edit --print-path --agent NAME` and edit the file yourself".into(),
        }
        .into());
    }
    let named = args.named()?;
    let paths: Vec<PathBuf> = if named.is_empty() {
        vec![ctx.config.paths.repository.clone()]
    } else {
        named
            .iter()
            .map(|name| editable_path(ctx, name, only))
            .collect::<Result<_>>()?
    };
    if print_path {
        for path in &paths {
            println!("{}", path.display());
        }
        return Ok(0);
    }
    let command = editor();
    let mut words = command.split_whitespace();
    let program = words.next().unwrap_or("vim");
    let shown: Vec<String> = paths
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    println!("Editing {}", shown.join("\n"));
    let status = std::process::Command::new(program)
        .args(words)
        .args(&paths)
        .status()
        .map_err(|error| anyhow!("could not start the editor `{command}` ({error}). Set $HOMEBREW_EDITOR or $EDITOR to an editor on your PATH"))?;
    let official = paths.iter().any(|path| {
        path.starts_with(ctx.config.paths.taps().join("homebrew/homebrew-core"))
            || path.starts_with(ctx.config.paths.taps().join("homebrew/homebrew-cask"))
    });
    if official && std::env::var_os("HOMEBREW_NO_ENV_HINTS").is_none() {
        let from_source = if only == Only::Cask {
            ""
        } else {
            " --build-from-source"
        };
        let no_api = if std::env::var_os("HOMEBREW_NO_INSTALL_FROM_API").is_some() {
            ""
        } else {
            "HOMEBREW_NO_INSTALL_FROM_API=1 "
        };
        println!(
            "To test your local edits, run:\n  {no_api}fm install{from_source} --verbose --debug {}",
            named.join(" ")
        );
    }
    Ok(status.code().map_or(1, |code| code.clamp(0, 255) as u8))
}

/// `log [-p] [--stat] [--oneline] [-1] [-n N] [name]`: `git log` of a
/// formula or cask file in its tap, or of the repository.
pub fn log(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let only = only(args)?;
    let mut git_args: Vec<String> = Vec::new();
    if args.flag(&["--patch", "-p"]) {
        git_args.push("--patch".into());
    }
    if args.flag(&["--stat"]) {
        git_args.push("--stat".into());
    }
    if args.flag(&["--oneline"]) {
        git_args.push("--oneline".into());
    }
    if args.flag(&["-1"]) {
        git_args.push("-1".into());
    }
    if let Some(count) = args.value("--max-count").or_else(|| args.value("-n")) {
        git_args.extend(["--max-count".into(), count]);
    }
    let named = args.named()?;
    let (dir, file) = match named.first() {
        None => (ctx.config.paths.repository.clone(), None),
        Some(name) => {
            let path = editable_path(ctx, name, only)?;
            let dir = path.parent().map(PathBuf::from).unwrap_or_default();
            (dir, Some(path))
        }
    };
    if let Some(top) = std::process::Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(&dir)
        .output()
        .ok()
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        && std::path::Path::new(&top).join(".git/shallow").exists()
    {
        ferment_core::ui::warn(&format!(
            "{top} is a shallow clone so only partial output will be shown.\nTo get a full clone, run:\n  git -C \"{top}\" fetch --unshallow"
        ));
    }
    if let Some(file) = &file {
        git_args.extend(["--follow".into(), "--".into(), file.display().to_string()]);
    }
    let status = std::process::Command::new("git")
        .arg("log")
        .args(&git_args)
        .current_dir(&dir)
        .status()
        .map_err(|error| anyhow!("could not run git ({error}). Install git and try again"))?;
    Ok(status.code().map_or(1, |code| code.clamp(0, 255) as u8))
}

/// `command name...`: where a command is implemented: fm itself for
/// built-in commands, else the external command's path.
pub fn command(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let named = args.named()?;
    if named.is_empty() {
        bail!(
            "Invalid usage: This command requires at least 1 command argument.\nExample: fm command install"
        );
    }
    let ourselves = std::env::current_exe().unwrap_or_else(|_| "fm".into());
    for name in &named {
        if super::command_names().any(|known| known == name) {
            println!("{}", ourselves.display());
        } else if let Some(path) = super::external_command(&ctx.config, name) {
            println!("{}", path.display());
        } else {
            bail!(
                "Unknown command: fm {name}\nRun `fm commands` to list the commands ferment supports"
            );
        }
    }
    Ok(0)
}

/// `completions [state|link|unlink]`: whether external tap completions are
/// linked into the prefix, as brew's command.
pub fn completions(ctx: &mut Ctx, args: &mut Args) -> Result<u8> {
    let named = args.named()?;
    let paths = &ctx.config.paths;
    match named.first().map(String::as_str) {
        None | Some("state") => {
            if ferment_core::completions::linked(paths) {
                println!("Completions are linked.");
            } else {
                println!("Completions are not linked.");
            }
        }
        Some("link") => {
            ferment_core::completions::link_all(paths)?;
            println!("Completions are now linked.");
        }
        Some("unlink") => {
            ferment_core::completions::unlink_all(paths)?;
            println!("Completions are no longer linked.");
        }
        Some(other) => bail!(
            "Invalid usage: unknown subcommand `{other}` for `fm completions`. Use state, link or unlink"
        ),
    }
    Ok(0)
}

/// Commands whose arguments are package names, and installed-package ones.
const PACKAGE_COMMANDS: &str = "install info abv desc home homepage deps uses fetch cat edit formula options log exec run --cache --prefix";
const INSTALLED_COMMANDS: &str =
    "uninstall remove rm reinstall upgrade link ln unlink pin unpin postinstall";

/// `completion bash|zsh|fish`: a shell completion script for fm itself
/// (zerobrew's `zb completion`).
pub fn completion(_: &mut Ctx, args: &mut Args) -> Result<u8> {
    let named = args.named()?;
    let commands: Vec<&str> = super::command_names()
        .filter(|name| !name.starts_with('-'))
        .collect();
    let commands = commands.join(" ");
    let script = match named.first().map(String::as_str) {
        Some("bash") => format!(
            r#"# bash completion for fm and ferment
_fm() {{
  local cur=${{COMP_WORDS[COMP_CWORD]}}
  if [ "$COMP_CWORD" -eq 1 ]; then
    COMPREPLY=($(compgen -W "{commands}" -- "$cur"))
    return
  fi
  case " {PACKAGE_COMMANDS} " in *" ${{COMP_WORDS[1]}} "*)
    COMPREPLY=($(compgen -W "$(fm formulae 2>/dev/null) $(fm casks 2>/dev/null)" -- "$cur")); return ;;
  esac
  case " {INSTALLED_COMMANDS} " in *" ${{COMP_WORDS[1]}} "*)
    COMPREPLY=($(compgen -W "$(fm list -1 2>/dev/null)" -- "$cur")); return ;;
  esac
}}
complete -o default -F _fm fm ferment
"#
        ),
        Some("zsh") => format!(
            r#"#compdef fm ferment
_fm() {{
  if (( CURRENT == 2 )); then
    compadd -- {commands}
    return
  fi
  case " {PACKAGE_COMMANDS} " in *" ${{words[2]}} "*)
    compadd -- $(fm formulae 2>/dev/null) $(fm casks 2>/dev/null); return ;;
  esac
  case " {INSTALLED_COMMANDS} " in *" ${{words[2]}} "*)
    compadd -- $(fm list -1 2>/dev/null); return ;;
  esac
  _files
}}
compdef _fm fm ferment
"#
        ),
        Some("fish") => {
            let mut out = String::from("# fish completion for fm and ferment\n");
            for program in ["fm", "ferment"] {
                out.push_str(&format!(
                    "complete -c {program} -f -n '__fish_use_subcommand' -a '{commands}'\n"
                ));
                out.push_str(&format!(
                    "complete -c {program} -f -n '__fish_seen_subcommand_from {PACKAGE_COMMANDS}' -a '(fm formulae 2>/dev/null; fm casks 2>/dev/null)'\n"
                ));
                out.push_str(&format!(
                    "complete -c {program} -f -n '__fish_seen_subcommand_from {INSTALLED_COMMANDS}' -a '(fm list -1 2>/dev/null)'\n"
                ));
            }
            out
        }
        other => bail!(
            "Invalid usage: `fm completion` needs a shell: bash, zsh or fish (got {}). Example: fm completion zsh > ~/.zfunc/_fm",
            other.unwrap_or("nothing")
        ),
    };
    print!("{script}");
    Ok(0)
}

/// `man [directory]`: write the fm(1) manual page (zerobrew's `zb man`),
/// to standard output without a directory.
pub fn man(_: &mut Ctx, args: &mut Args) -> Result<u8> {
    let named = args.named()?;
    let mut page = String::from(
        ".TH FM 1 \"\" \"ferment\" \"User Commands\"\n.SH NAME\nfm, ferment \\- a fast, drop-in replacement for Homebrew\n.SH SYNOPSIS\n.B fm\n\\fICOMMAND\\fR [\\fIOPTIONS\\fR] [\\fIFORMULA\\fR|\\fICASK\\fR ...]\n.SH DESCRIPTION\nferment installs Homebrew formulae and casks into Homebrew's prefix with brew's commands, options, output and environment variables.\n.SH COMMANDS\n",
    );
    for name in super::command_names() {
        page.push_str(&format!(".TP\n.B {}\n", name.replace('-', "\\-")));
    }
    page.push_str(&format!(
        ".SH SEE ALSO\n{}\n.br\nhttps://docs.brew.sh\n",
        super::DOCS_URL
    ));
    match named.first() {
        None => print!("{page}"),
        Some(dir) => {
            let dir = std::path::Path::new(dir).join("man1");
            std::fs::create_dir_all(&dir)?;
            for name in ["fm.1", "ferment.1"] {
                std::fs::write(dir.join(name), &page)?;
            }
            println!("{}", dir.join("fm.1").display());
        }
    }
    Ok(0)
}
