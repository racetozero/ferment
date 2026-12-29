# ferment 🍻

[![CI](https://github.com/racetozero/ferment/actions/workflows/ci.yml/badge.svg)](https://github.com/racetozero/ferment/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/racetozero/ferment?sort=semver)](https://github.com/racetozero/ferment/releases/latest)
[![Downloads](https://img.shields.io/github/downloads/racetozero/ferment/total)](https://github.com/racetozero/ferment/releases)
[![Homebrew](<https://img.shields.io/badge/dynamic/regex?url=https%3A%2F%2Fraw.githubusercontent.com%2Fracetozero%2Fhomebrew-tap%2Fmain%2FFormula%2Fferment.rb&search=version%20%22(%5B%5E%22%5D%2B)%22&replace=v%241&label=Homebrew&logo=homebrew>)](https://github.com/racetozero/homebrew-tap/blob/main/Formula/ferment.rb)
[![Platforms](https://img.shields.io/badge/platform-macOS%20%7C%20Linux-lightgrey)](#install)
[![Rust](https://img.shields.io/badge/Rust-stable-orange?logo=rust)](https://github.com/racetozero/ferment/blob/main/rust-toolchain.toml)
[![License: MIT](https://img.shields.io/badge/License-MIT-blue)](LICENSE)

<table>
  <tr>
    <th width="50%">Install</th>
    <th width="50%">Update and upgrade</th>
  </tr>
  <tr>
    <td valign="top"><img alt="fm installing azure-cli" src="https://github.com/user-attachments/assets/2d02873e-efab-4290-b2d7-8d8f4ee441fe" /></td>
    <td valign="top"><img alt="fm updating taps and upgrading packages" src="https://github.com/user-attachments/assets/9fdf7501-3c61-4c12-a3a7-ae458eb263e7" /></td>
  </tr>
</table>

A [ridiculously fast](#performance) drop-in replacement for
[Homebrew](https://brew.sh) on macOS and Linux. It installs formulae, casks,
and packages from third-party taps, and it uses the same files as `brew`, so
you can switch between the two at any time. 🍺

ferment is written from scratch in Rust. It reads and writes the same prefix,
Cellar, Caskroom, download cache, and `INSTALL_RECEIPT.json` files as `brew`.
The command is `fm` (or `ferment`), and its commands, flags, output, exit
codes, and `HOMEBREW_*` environment variables follow brew 7.

ferment takes its name from what happens after you brew.

## Why ferment

- **Install faster.** On Linux, a cold install takes 1.6 to 6 times less time
  than with brew. Reinstalls from the cache take milliseconds.
- **Use less memory.** An install peaks at 12 to 25 MB of memory, against 79
  to 101 MB for brew, even for a 1.4 GB bottle.
- **Get answers at once.** `info`, `outdated`, and `deps` return in 3 to 31 ms,
  against 200 to 1,000 ms for brew.
- **Use third-party taps.** ferment installs tap formulae and casks, including
  formulae built from source, with its own Ruby interpreter. It does not need
  Ruby or brew. zerobrew cannot install packages from third-party taps.
- **Keep your setup.** ferment uses your existing prefix and packages, and
  each tool can uninstall what the other installed.
- **Work behind a corporate proxy.** Downloads and git use the certificates
  your operating system trusts, including those that an MDM profile or a
  TLS-inspecting proxy adds. `HTTPS_PROXY` and `NO_PROXY` work.
- **Stay safe.** ferment verifies the signature of Homebrew's package index,
  checks the SHA-256 checksum of every bottle, and refuses archives that try
  to write outside their destination. It also checks that Homebrew's own build
  system signed each homebrew/core bottle, offline, as brew does. To skip that
  check, set `HOMEBREW_NO_VERIFY_ATTESTATIONS=1`.

## Install

macOS and Linux:

```bash
curl -fsSL https://raw.githubusercontent.com/racetozero/ferment/main/install.sh | sh
```

The installer selects the correct release for your system, verifies its
SHA-256 checksum, and installs `fm` and `ferment` in `~/.local/bin`. On Linux,
if your system's glibc is too old for the glibc release, the installer uses
the musl release. It adds `~/.local/bin` to your shell's startup file (bash,
zsh, fish, or sh). Open a new terminal after installation.

Update ferment and all your packages with one command:

```bash
fm upgrade
```

`fm upgrade` without package names also installs a newer ferment release.
To update only ferment, run `fm self-update`. To make `fm upgrade` leave
ferment alone, set `FERMENT_NO_SELF_UPDATE=1`.

`fm self-update --check --json` compares the installed version with the latest
release or the target given by `--version`. It never installs anything.

```json
{"current_version":"0.0.3","target_version":"0.0.4","update_available":true}
```

The check exits 1 for a newer target and 0 otherwise. Errors exit nonzero
and leave stdout empty. In agent mode, `--check --json` returns these fields
in `data` with `ok: true` even for exit 1. Errors use the usual `ok: false`
envelope. Without `--json`, agent mode still returns `data.lines`.

Homebrew on macOS and Linux:

```bash
brew install racetozero/tap/ferment
```

A package manager then owns the binary, so `fm self-update` does not replace
it. `fm upgrade` upgrades it as a tap formula, with your other packages.

## Start in two commands

Download the package index and install a package:

```bash
fm update
fm install wget
```

`fm update` downloads Homebrew's signed package index and pulls your taps.
It updates package data only. `fm upgrade` updates packages and ferment.

## Use it like brew

The commands you already know work the same way:

```bash
fm install wget ripgrep           # formulae from bottles, dependencies in parallel
fm install --cask firefox         # casks: dmg, zip, pkg, fonts, and binaries
fm install hashicorp/tap/vault    # packages from third-party taps
fm upgrade                        # everything outdated: formulae, casks, and tap packages
fm uninstall wget
fm list --versions
fm info wget
fm search /^rip/
fm deps --tree git
fm outdated
fm services start postgresql@17
fm bundle                         # install, check, dump, and clean up a Brewfile
fm doctor
fm vulns                          # known vulnerabilities in installed packages
fm cleanup
fm autoremove
eval "$(fm shellenv)"
```

Run `fm help` for the full list, or `fm help <command>` for one command.

### Apps that update themselves

When a single-app cask marked `auto_updates` has already updated itself,
`fm upgrade` can refresh its receipt without downloading or reinstalling
the app. The same applies to `fm install` on an installed cask. If the
app is ahead of the package index, `fm list --versions` shows the newest
cask version ferment can verify.

The install actions must still match. New uninstall and zap instructions
are saved for later. Pinned casks, ambiguous installs, read-only commands
and dry runs leave the receipt alone.

Use `fm tab --refresh --cask example` to refresh just the named receipts.
This works even when `fm outdated` omits the app. It uses the cached index
or an existing local tap and never installs or downloads a package. Run
`fm update` separately if the index is missing or stale.

Add `--json` for a `casks` array in request order. Each token appears once.
A `refreshed` result includes `before` and `after`. A `current` result means
the receipt's `version` matches the local catalog. A `skipped` or `error`
result includes a `reason`. Errors cause a nonzero exit after the remaining
casks have been checked. Successful changes are kept.

#### Verify a specific app before writing

On macOS an updater with independent publisher and build information can
require an exact match. Pass one official cask and one JSON object on stdin
(up to 4096 bytes). For example, save the following as `expected.json`.

```json
{
  "token": "example", "from": "1.9", "version": "1.10", "build": "21",
  "app": "Example.app", "bundle_id": "org.example.App", "team_id": "ABC123DE45"
}
```

```sh
fm tab --refresh --cask --expect-stdin --json example < expected.json
```

Supply the identity from a trusted source independent of the installed
app. This mode verifies the cached signed catalog for the current platform,
the Developer ID signature, bundle identifier, team, exact release and build.
Checks run locally and do not request online revocation or notarization data.
Only compact receipts for a single app in `/Applications` with unchanged
uninstall and zap actions qualify.

The command checks again after exchanging the record. If verification fails,
it restores the original when both copies and the lock are still intact.
On a conflicting write it preserves the backup and reports its path on
stderr. Retrying the same input rechecks the evidence before reporting
`current`. A failed check exits nonzero. There is no automatic fallback to a
less restrictive refresh.

#### Verify an app installed by a package

A compact receipt can omit the original installer action. For an updater
that independently knows the installer and the signed app's version
scheme, the same `--expect-stdin` command also accepts this form.

```json
{
  "token": "example", "from": "1.2.3.9", "version": "1.2.3.10", "build": "10",
  "app": "Example.app", "bundle_id": "org.example.App", "team_id": "ABC123DE45",
  "pkg": {
    "file": "Example.pkg", "id": "org.example.pkg",
    "release_key": "ReleaseVersion", "channel_key": "ReleaseChannel",
    "channel": "preview"
  }
}
```

Both versions must have four decimal components. Here the signed
`ReleaseVersion` must be `1.2.3`, `CFBundleVersion` must be `10` and
`ReleaseChannel` must be `preview`. The system installer receipt must
match the package ID and build, with volume `/` and location `Applications`.

Only the exact sequence of uninstall, one plain `pkg` and zap is supported.
The installer filename and literal `pkgutil` ID must match the signed
catalog. Scripts, multiple packages and changed removal actions are refused.

Only `.metadata` is exchanged. A new version needs an empty staging
directory. Prior staged files stay under their original versions and may
remain after a normal uninstall. This command never runs an installer or
modifies the macOS installer database.

### Third-party taps

ferment reads tap formulae and casks with its own Ruby interpreter. It never
runs brew. It can:

- Pour tap bottles, and install prebuilt binaries and casks.
- Build formulae from source the way brew does, with build dependencies,
  patches, resources, git sources, compiler wrappers, Python virtual
  environments, and brew's linkage fixes and cleaner.
- Use the standard build arguments for configure, CMake, cargo, Go, Meson,
  npm, pip, Cabal, and Zig.
- Run cask `preflight` and `postflight` blocks.

Tap trust follows brew 7. ferment shares brew's `trust.json`, and supports
`fm trust`, `fm untrust`, and `HOMEBREW_NO_REQUIRE_TAP_TRUST`.

When a tap uses Ruby that ferment does not support yet, the install stops and
names the part that ferment cannot read.

### Switch between fm and brew

ferment and brew use the same files, so you can use both on the same
computer. To make scripts that call `brew` use ferment, run:

```bash
fm install-alias
```

This adds a `brew` link next to `fm`. It never replaces an existing `brew`.
Run `fm install-alias --remove` to undo it. You can also use
`alias brew=fm` in your shell.

ferment also has zerobrew's set-up commands:

- `fm init`: create the prefix directories and add `fm shellenv` to your shell
  profile.
- `fm gc`: empty the reinstall store.
- `fm reset`: delete ferment's caches. Installed packages stay.

### Browse and manage in a terminal interface

```bash
fm tui
```

Type to search every formula and cask, press Enter to install, and press Tab
to see installed packages. There, `u` upgrades, `U` upgrades everything
outdated, `d` uninstalls, and `p` pins or unpins. Press `?` for all keys.
Each change runs the real `fm` command, so its rules and output are the same
as on the command line.

When you install at a terminal, each download shows a progress bar on
standard error. Piped output and `HOMEBREW_NO_PROGRESS=1` show none.

## Use ferment from coding agents

Add `--agent` to any command, or set `FERMENT_AGENT=1`. ferment then prints
exactly one JSON line on stdout, never prompts, and shows no colors or
progress bars. Logs stay on stderr.

```json
{"ok":true,"command":"info","data":{"formulae":[...],"casks":[...]},"meta":{"exit_code":0}}
{"ok":false,"command":"install","error":{"code":"not_found","message":"No available formula or cask with the name \"wgt\".","fix":"Search for it with `fm search wgt`"},"meta":{"exit_code":4}}
```

`data` is the command's JSON when it has a JSON form (`info`, `outdated`,
`doctor`, `vulns`, `services`, `tap-info`), else `{"lines": [...]}`.
Warnings go in `meta.warnings`. A step that needs `sudo` fails at once
instead of asking for a password.

| Code | `error.code`                         | Meaning                                   |
| ---: | ------------------------------------ | ----------------------------------------- |
|    0 |                                      | Success                                   |
|    1 | `internal`                           | Internal error                            |
|    2 | `permission`                         | Missing permission                        |
|    3 | `invalid`, `confirmation_required`   | Invalid input, or a command that must ask |
|    4 | `not_found`                          | No such package                           |
|    5 | `network`                            | Network error                             |
|    6 | `unsupported`                        | Not supported by ferment yet              |
|    7 | `busy`                               | Another process installs the same package |
|    8 | `untrusted`                          | A third-party tap needs trust             |

Install the skill that teaches agents to use ferment:

```bash
npx skills add racetozero/ferment
fm skill --install ~/.claude/skills
```

## Performance

Lower is better. **Bold** marks each ferment result that is the best of the
tools in its table. "(tie)" marks a lead that is inside the run-to-run
variation.

### Linux installs

Docker on arm64, each tool at its native prefix. brew 7.0.21, and zerobrew
0.4.2 built from source with its index refresh off. Median of 3 runs. Time is
wall time, and memory is peak RSS.

Cold install, with nothing cached:

| Package     | brew            | zerobrew       | ferment            |
| ----------- | --------------: | -------------: | -----------------: |
| jq          | 2.24 s, 79 MB   | 0.49 s, 15 MB  | **0.36 s, 12 MB**  |
| wget        | 15.9 s, 91 MB   | 3.94 s, 50 MB  | **3.40 s, 22 MB**  |
| go          | 9.88 s, 101 MB  | 7.43 s, 92 MB  | **6.06 s, 15 MB**  |
| python@3.13 | 16.9 s, 100 MB  | 4.32 s, 51 MB  | **4.01 s, 21 MB**  |

Warm reinstall. For brew and ferment, the bottle is cached. For zerobrew, its
unpacked store is kept after `zb uninstall`. ferment's reinstall store is off
on this file system.

| Package     | brew            | zerobrew        | ferment                  |
| ----------- | --------------: | --------------: | -----------------------: |
| jq          | 1.57 s, 79 MB   | 0.01 s, 8.8 MB  | 0.01 s, **8.5 MB** (tie)     |
| wget        | 13.8 s, 89 MB   | 0.54 s, 14.3 MB | **0.46 s** (tie), 14.3 MB    |
| go          | 3.77 s, 101 MB  | 0.21 s, 8.9 MB  | 0.50 s, 9.3 MB               |
| python@3.13 | 19.4 s, 95 MB   | 0.36 s, 12.9 MB | **0.32 s** (tie), 13.9 MB    |

ferment is faster than brew in every row. zerobrew reinstalls go faster on
file systems without copy-on-write, because it hard-links kegs to its store.
ferment does not, because brew and post-install steps change files inside
kegs. Cold installs of large bottles are limited by the network for all three
tools.

### macOS installs

macOS 27 on Apple Silicon, both tools in a scratch prefix (this slows
zerobrew). brew is not in this table, because brew runs only in
`/opt/homebrew`. Median of 5 hyperfine runs. Run-to-run variation was not
recorded for this table.

Cold install:

| Package              | zerobrew        | ferment               |
| -------------------- | --------------: | --------------------: |
| jq                   | 627 ms, 23 MB   | **394 ms, 18 MB**     |
| libheif (13 kegs)    | 2.31 s, 57 MB   | **2.24 s, 25 MB**     |
| sdl2_image (23 kegs) | 3.54 s, 55 MB   | **3.39 s, 25 MB**     |
| go                   | 9.21 s, 91 MB   | **6.36 s, 22 MB**     |

Warm reinstall. ferment's reinstall store clones kegs with copy-on-write on
APFS. "Bottle only" is a reinstall with the store turned off.

| Package              | zerobrew        | ferment, store        | ferment, bottle only  |
| -------------------- | --------------: | --------------------: | --------------------: |
| jq                   | 109 ms, 17 MB   | **8 ms, 11 MB**       | **17 ms, 12 MB**      |
| libheif (13 kegs)    | 157 ms, 19 MB   | **39 ms, 11 MB**      | **127 ms, 18 MB**     |
| sdl2_image (23 kegs) | 189 ms, 18 MB   | **68 ms, 12 MB**      | 238 ms, 19 MB         |
| go                   | 261 ms, 17 MB   | **148 ms, 9 MB**      | 943 ms, **15 MB**     |

### Commands that only read

| Command                        | Platform           | brew   | zerobrew    | ferment          |
| ------------------------------ | ------------------ | -----: | ----------: | ---------------: |
| `info jq`                      | Linux              | 202 ms | —           | **3.2 ms**       |
| `deps --tree jq`               | Linux              | 229 ms | —           | **2.8 ms**       |
| `info wget`                    | macOS, 141 kegs    | 981 ms | —           | **31 ms**        |
| `outdated`                     | macOS, 141 kegs    | 721 ms | —           | **14 ms**        |
| `deps --tree git`              | macOS, 141 kegs    | 360 ms | —           | **8 ms**         |
| `list`, `info`, and `outdated` | macOS, scratch     | —      | about 100 ms each | **5 to 7 ms each** |

### Third-party taps

Linux, December 2026. 60 packages chosen from third-party taps: 12 bottles,
16 source builds, 17 prebuilt binaries and other formulae, and 15 casks. A
package counts only if it installs and its program runs.

| Result                                      | brew    | zerobrew | ferment   |
| ------------------------------------------- | ------: | -------: | --------: |
| Installed and runs, of 60                   | 31      | 2        | 26        |
| Bottles, of 12                              | 7       | 2        | 5         |
| Source builds, of 16                        | 5       | 0        | 4         |
| Prebuilt binaries and other, of 17          | 9       | 0        | 8         |
| Casks, of 15                                | 10      | 0        | 9         |
| Total time, 23 packages both brew and ferment install | 1,155 s | — | **433 s** |
| Median time per package, same 23            | 8 s     | —        | **1 s**   |

Many packages that fail for both tools are broken in their taps. ferment
installed 3 packages that brew did not. Since this run, ferment has fixed some
of the packages it missed, such as those that need `uses_from_macos`
dependencies.

### How ferment stays fast

- **One signed index, read on demand.** `fm update` downloads Homebrew's
  per-platform package index (4 MB compressed), verifies its RSA-PSS
  signature once, and writes a compact binary index. A command reads only the
  tables it needs and parses one record. There is no Ruby start-up and no
  JSON tree.
- **Download, verify, and unpack in one pass.** Each bottle downloads on its
  own connection, so a slow one does not hold back the others. ferment hashes,
  inflates, and writes each chunk while the rest arrives.
  Small files go to writer threads through one 8 MiB queue that all bottles
  share, so memory does not grow with bottle size. llvm@21 unpacks 1.4 GB in
  20 MB of memory.
- **Relocation without subprocesses.** ferment rewrites Mach-O load commands,
  ELF RPATH and interpreter entries, and text placeholders in place, and
  touches only changed bytes. It re-hashes ad-hoc code signatures page by
  page instead of running `codesign`, which takes about 38 ms per file.
- **Reinstalls clone.** ferment clones each relocated keg with copy-on-write
  into `<prefix>/var/ferment/kegs` (APFS `clonefile`, or `FICLONE` on btrfs and
  XFS). A reinstall clones it back instead of unpacking. The store shares data
  blocks with the installed keg and is never hard-linked to it. `fm cleanup`
  prunes it. On file systems without copy-on-write (ext4, Docker overlay),
  the store is off unless you set `FERMENT_KEG_STORE=1`.
- **No database.** The Cellar is the state, as it is for brew.

### Profile-guided release builds

Release builds are trained on `fm` commands in a scratch prefix, then
rebuilt with that profile. Held-out commands on Apple Silicon, median of 3
trials:

| Measure                  | Standard build | Optimized build | Change         |
| ------------------------ | -------------: | --------------: | -------------: |
| Geometric mean latency   |         1.000x |          0.991x | 0.88% faster   |
| Executable size          |        9.30 MB |         8.46 MB | 9.04% smaller  |
| gzip size                |        4.65 MB |         4.34 MB | 6.57% smaller  |

Run `just pgo-bench` to repeat it.

### Repeat

```bash
just bench-linux     # Linux installs against brew and zerobrew, in a container with real Homebrew
just bench-taps      # third-party tap packages, in the same container
SCRATCH=/some/empty/dir ZB=/path/to/zb just bench-macos   # macOS installs against zerobrew
```

## Differences from brew

- **Building homebrew/core formulae from source:** `--build-from-source` is
  not available yet. homebrew/core formulae install from bottles.
- **Tap Ruby that ferment cannot read:** the install stops with an error that
  names the construct. Examples are Subversion and Mercurial downloads, a
  formula that reads another formula's version, and commands that run while a
  formula loads. ferment refuses the last on purpose.
- **Updates:** `brew update` updates brew itself. `fm update` updates only
  package data, and `fm upgrade` or `fm self-update` updates ferment.
- **Disk space after uninstall:** on copy-on-write file systems,
  `fm uninstall` keeps the keg's store entry, so it frees less space than
  `brew uninstall`. `fm cleanup` prunes entries unused for
  `HOMEBREW_CLEANUP_MAX_AGE_DAYS` (120 days by default).
  `fm cleanup --prune=all` removes them all.
- **brew's own Ruby tools:** `irb`, `ruby`, `rubocop`, `typecheck`, and other
  commands that exist only for brew's Ruby code are not in ferment. External
  commands (`brew-<name>` or `fm-<name>` on `PATH`, or in a tap's `cmd/`) run
  directly.

## Compatibility

ferment follows [brew 7.0.23](https://github.com/Homebrew/brew/releases/tag/7.0.23).
A weekly check reports each newer Homebrew release, with a link to its
changes, and any change to the Sigstore keys that verify bottles. Run it with
`just upstream`.

## Development

Use Rust stable and cargo-nextest:

```bash
just check    # cargo fmt, clippy with -D warnings, and nextest
just test     # nextest only; pass a filter, such as `just test tap`
just build    # release build with fat LTO
```

## Release

1. Set `[workspace.package].version` in `Cargo.toml`.
2. Run `cargo check --workspace` to update `Cargo.lock`.
3. Run `just release-check VERSION`.
4. Commit the version and the lock file.
5. Run `just release VERSION` from a clean `main` branch.

The release workflow publishes the archives and the formula in
[racetozero/homebrew-tap](https://github.com/racetozero/homebrew-tap).

## License

MIT.
