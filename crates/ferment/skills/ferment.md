---
name: ferment
description: Use the `fm` CLI (ferment, a fast drop-in replacement for Homebrew) to search, inspect, install, upgrade and remove Homebrew formulae, casks and third-party tap packages on macOS and Linux. Use when a task needs a command-line tool or app installed, when someone asks what is installed or outdated, or instead of `brew`.
---

# ferment

`fm` takes the same commands, flags and package names as `brew`. Always add `--agent` (or set `FERMENT_AGENT=1`). Agent mode never prompts, shows no progress bars or colors, and prints exactly one JSON line on stdout:

```json
{"ok":true,"command":"info","data":{"formulae":[...],"casks":[...]},"meta":{"exit_code":0}}
{"ok":false,"command":"install","error":{"code":"not_found","message":"...","fix":"..."},"meta":{"exit_code":4}}
```

- `data` is the command's JSON (`info`, `outdated`, `doctor`, `vulns`, `services`, `tap-info`), else `{"lines": [...]}` with one entry per output line, else `null`.
- `meta.warnings` lists warnings, such as "already installed".
- `error.code`: `invalid`, `not_found`, `permission`, `network`, `busy` (another brew or fm process is installing the same package), `untrusted` (a third-party tap needs trust), `unsupported`, `confirmation_required`, `internal`. Do what `error.fix` says, or tell the user.
- Exit codes: 0 ok, 1 internal, 2 permission, 3 invalid input or confirmation required, 4 not found, 5 network, 6 unsupported, 7 busy, 8 untrusted. `fm outdated`, `fm doctor` and `fm list --versions NAME` also exit 1 with `ok: true` when they find something (or nothing); read `ok` and `data`, not only the exit code. When one of several packages fails, `ok` is false and `meta.errors` lists every error.
- Logs go to stderr. Never run `sudo fm`.

## Find and inspect

- Search names: `fm search --agent TEXT`, or a regular expression `fm search --agent /^lib.*ssl/`.
- Details: `fm info --agent NAME` gives brew's `--json=v2` record (versions, dependencies, `installed`, `outdated`, `caveats`).
- Installed: `fm list --agent` (formulae and casks), `fm list --agent --versions`.
- What needs an update: `fm outdated --agent`.
- Dependencies: `fm deps --agent --tree NAME`, reverse: `fm uses --agent --installed NAME`.

## Change

- Install: `fm install --agent NAME...`. A cask: `--cask NAME`. A third-party tap package: `user/repo/name`.
- Check first with `--dry-run`: `fm install --agent --dry-run NAME` lists what would be installed.
- Upgrade: `fm upgrade --agent [NAME...]`. Without names it upgrades everything and also updates ferment itself; set `FERMENT_NO_SELF_UPDATE=1` to skip that.
- Remove: `fm uninstall --agent NAME`. It refuses when another package needs NAME; only pass `--ignore-dependencies` when the user asks.
- Change only what the user asked for. Do not run `fm cleanup`, `fm autoremove`, `fm reset` or `fm upgrade` without names on your own.

## Third-party taps

- A tap package that is not trusted fails with `untrusted`. Ask the user before `fm trust user/repo` (the whole tap) or `fm trust --formula user/repo/name`.
- A tap file that uses Ruby ferment cannot read fails with `unsupported`; tell the user, and do not fall back to `brew`.

## Other commands

- `fm doctor --agent`: problems with the installation, each with `remediation.commands`.
- `fm update --agent`: refresh the package index and taps.
- `fm self-update --check --json --agent` reports `current_version`, `target_version` and `update_available` in `data`. A newer version gives `ok: true` and exit 1.
- `fm skill --agent`, `--list`, `--install DIR`: this skill.
