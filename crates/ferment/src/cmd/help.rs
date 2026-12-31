//! Help for one command: `fm help <command>` and `fm <command> --help`.
//! Commands without their own entry print the general usage.

/// `(commands, text)`: the names a help text answers to, and the text.
const HELP: &[(&[&str], &str)] = &[
    (
        &["install", "instal"],
        "Usage: fm install [options] formula|cask [...]

Install formulae and casks, with their dependencies. Bottles download in
parallel; names can be user/repo/name for a third-party tap.

  -n, --dry-run            Show what would be installed, change nothing
  -f, --force              Install even if the package is already installed
      --cask               Treat every name as a cask
      --formula            Treat every name as a formula
      --ignore-dependencies  Do not install dependencies
      --only-dependencies  Install the dependencies, not the package
      --skip-link          Do not link into the prefix
      --skip-post-install  Do not run the post-install step
      --overwrite          Replace files that other packages linked
      --appdir=DIR         Cask: install apps into DIR
      --no-quarantine      Cask: do not quarantine the download
      --require-sha        Cask: refuse casks without a checksum
      --agent              One JSON line on stdout, for coding agents",
    ),
    (
        &["fetch"],
        "Usage: fm fetch [options] formula [...]
       fm fetch --cask cask [...]

Download bottles or casks into the cache without installing them.
Casks can be named as user/repo/token for a third-party tap.

      --formula, --formulae  Treat every name as a formula (default)
      --deps                 Include formula dependencies
      --cask, --casks        Treat every name as a cask
  -f, --force                Delete a cached cask download and download it again
      --agent                One JSON line on stdout, for coding agents",
    ),
    (
        &["reinstall"],
        "Usage: fm reinstall [options] formula|cask [...]

Uninstall and install again, keeping how each package was installed.

  -n, --dry-run   Show what would be reinstalled
      --cask      Treat every name as a cask
      --formula   Treat every name as a formula
      --agent     One JSON line on stdout, for coding agents",
    ),
    (
        &["upgrade"],
        "Usage: fm upgrade [options] [formula|cask ...]

Upgrade outdated packages. Without names: every outdated formula, cask and
tap package, and then ferment itself (set FERMENT_NO_SELF_UPDATE=1 to skip).

  -n, --dry-run         Show what would be upgraded
      --cask            Only casks
      --formula         Only formulae
  -g, --greedy          Also check self-updating and version :latest casks
      --greedy-latest   Also check version :latest casks
      --agent           One JSON line on stdout, for coding agents",
    ),
    (
        &["tab"],
        "Usage: fm tab (--installed-on-request|--no-installed-on-request) [--formula|--cask] name [...]
       fm tab --refresh --cask [--json] cask [...]
       fm tab --refresh --cask --expect-stdin [--json] cask

Change whether a package was installed on request, or refresh named cask
receipts for apps that updated themselves. Refresh uses only the cached
index and local taps. It never installs or downloads a package.

      --expect-stdin   Require one trusted JSON identity and version plan
                       on stdin (macOS, official casks only). A single
                       installer also requires explicit package details.
                       See the README for both input formats.
      --json           With --refresh, report each cask and its receipt status",
    ),
    (
        &["uninstall", "remove", "rm"],
        "Usage: fm uninstall [options] formula|cask [...]

Remove packages. Refuses when another installed package needs one of them.

  -n, --dry-run              Show what would be removed
  -f, --force                Remove every installed version
      --ignore-dependencies  Remove even when other packages need it
      --zap                  Cask: also remove its settings and caches
      --cask                 Treat every name as a cask
      --formula              Treat every name as a formula
      --agent                One JSON line on stdout, for coding agents",
    ),
    (
        &["update"],
        "Usage: fm update [--force]

Download Homebrew's signed package index and pull every tap. It changes
package data only; `fm upgrade` changes packages and ferment.",
    ),
    (
        &["search", "-S"],
        "Usage: fm search [options] text|/regex/

Search formula and cask names; /regex/ is a regular expression.

      --desc      Also search descriptions
      --cask      Only casks
      --formula   Only formulae
      --agent     One JSON line on stdout, for coding agents",
    ),
    (
        &["info", "abv"],
        "Usage: fm info [options] [formula|cask ...]

Show a package: version, dependencies, caveats and what is installed.

      --json[=v2]   brew's JSON (v2 has formulae and casks)
      --installed   With --json: every installed package
      --cask        Treat every name as a cask
      --formula     Treat every name as a formula
      --agent       One JSON line on stdout, for coding agents",
    ),
    (
        &["list", "ls"],
        "Usage: fm list [options] [formula|cask ...]

List installed packages, or the files of the named ones.

      --versions   Show the installed versions
      --pinned     Only pinned formulae
      --cask       Only casks
      --formula    Only formulae
  -1, -l, -r, -t   One per line, long, reverse, by time
      --agent      One JSON line on stdout, for coding agents",
    ),
    (
        &["outdated"],
        "Usage: fm outdated [options] [formula|cask ...]

List installed packages with available upgrades. For version :latest,
list candidates without downloading. Upgrade skips unchanged downloads.
Exits 1 when a named package is listed.

      --json[=v2]       brew's JSON
  -g, --greedy          Also check self-updating and version :latest casks
      --greedy-latest   Also list version :latest candidates
      --cask            Only casks
      --formula         Only formulae
      --agent           One JSON line on stdout, for coding agents",
    ),
    (
        &["deps"],
        "Usage: fm deps [options] formula [...]

Show dependencies.

      --tree           As a tree
      --installed      Of every installed formula
      --include-build  Also build dependencies
      --direct, -1     Only direct dependencies
      --agent          One JSON line on stdout, for coding agents",
    ),
    (
        &["uses"],
        "Usage: fm uses [options] formula [...]

Show the formulae that depend on the named ones.

      --installed   Only installed formulae
      --recursive   Also indirect dependents
      --agent       One JSON line on stdout, for coding agents",
    ),
    (
        &["autoremove"],
        "Usage: fm autoremove [--dry-run]

Remove formulae that were installed only as dependencies and that nothing
needs any more.",
    ),
    (
        &["cleanup"],
        "Usage: fm cleanup [options] [formula|cask ...]

Remove old versions, stale downloads and unused reinstall-store entries.

  -n, --dry-run     Show what would be removed
  -s, --scrub       Also remove downloads of current versions
      --prune=DAYS  Remove downloads older than DAYS (all: everything)",
    ),
    (
        &["doctor", "dr"],
        "Usage: fm doctor [--json] [--list-checks] [check ...]

Check the installation and say how to fix each problem.",
    ),
    (
        &["tap"],
        "Usage: fm tap [options] [user/repo] [URL]

Add a third-party tap, or list the taps.

      --force          Allow homebrew/core and homebrew/cask
      --custom-remote  Change the remote of an existing tap",
    ),
    (
        &["trust", "untrust"],
        "Usage: fm trust|untrust [--tap|--formula|--cask|--command] [name ...]

Allow (or stop allowing) code from a third-party tap. brew 7 trust rules;
the store is shared with brew. Without names: list what is trusted.",
    ),
    (
        &["services"],
        "Usage: fm services [list|info|start|stop|restart|run|kill|cleanup] [formula|--all]

Manage launchd (macOS) or systemd (Linux) services of installed formulae.",
    ),
    (
        &["bundle"],
        "Usage: fm bundle [install|check|list|dump|cleanup] [--file=FILE]

Install, check, list, write or clean up the packages of a Brewfile.",
    ),
    (
        &["self-update", "selfupdate"],
        "Usage: fm self-update [--check [--json]] [--version X.Y.Z]

Replace fm with the newest release (or the given one), after checking its
SHA-256. A Homebrew-managed fm is upgraded with `fm upgrade` instead.

      --check   Check without installing. Exit 1 if a newer version is available.
      --json    With --check, print current_version, target_version and update_available.",
    ),
    (
        &["tui"],
        "Usage: fm tui

A terminal interface to search and install packages, and to upgrade,
uninstall, pin and unpin installed ones. Press ? inside it for the keys.",
    ),
    (
        &["skill"],
        "Usage: fm skill [--list] [--install DIR] [name]

Print the agent skill that teaches a coding agent to use fm, list the
skills, or install them into DIR (such as ~/.claude/skills).",
    ),
];

/// The help text of `command`, or the general usage.
pub fn text(command: &str) -> &'static str {
    HELP.iter()
        .find(|(names, _)| names.contains(&command))
        .map_or(super::paths::USAGE, |(_, text)| text)
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_help_entry_names_a_command() {
        for (names, text) in super::HELP {
            for name in *names {
                assert!(
                    super::super::COMMANDS
                        .iter()
                        .any(|(command, _)| command == name),
                    "help for `{name}` names no command"
                );
            }
            assert!(text.starts_with("Usage: fm "), "{names:?}");
        }
    }
}
