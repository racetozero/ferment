#!/usr/bin/env bash
# Compare the Homebrew release that ferment follows with the latest one.
# Exit 0: current. Exit 1: a newer release needs a parity review, or the
# Sigstore keys changed. Exit 2: error.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
manifest="$repo_root/Cargo.toml"
compat_source="$repo_root/crates/ferment/src/cmd/paths.rs"

metadata_value() {
  local key="$1"
  awk -v key="$key" '
    $0 == "[workspace.metadata.homebrew]" { in_table = 1; next }
    in_table && /^\[/ { exit }
    in_table {
      split($0, pair, "=")
      name = pair[1]
      gsub(/[[:space:]]/, "", name)
      if (name == key) {
        value = substr($0, index($0, "=") + 1)
        sub(/^[[:space:]]*"/, "", value)
        sub(/"[[:space:]]*$/, "", value)
        print value
        exit
      }
    }
  ' "$manifest"
}

repository="$(metadata_value repository)"
baseline_release="$(metadata_value release)"
release_commit="$(metadata_value release_commit)"
parity_commit="$(metadata_value parity_commit)"

if [[ -z "$repository" || -z "$baseline_release" || -z "$release_commit" || -z "$parity_commit" ]]; then
  echo "[workspace.metadata.homebrew] in $manifest needs repository, release, release_commit and parity_commit" >&2
  exit 2
fi

compat_version="$(sed -n 's/^pub const HOMEBREW_COMPAT_VERSION: &str = "\(.*\)";$/\1/p' "$compat_source")"
if [[ "$compat_version" != "$baseline_release" ]]; then
  echo "HOMEBREW_COMPAT_VERSION in $compat_source is '$compat_version', but Cargo.toml follows Homebrew $baseline_release. Set both to the same release." >&2
  exit 2
fi

if [[ -n "${HOMEBREW_LATEST_RELEASE:-}" ]]; then
  latest_release="$HOMEBREW_LATEST_RELEASE"
else
  if ! command -v gh >/dev/null 2>&1; then
    echo "gh is required to check the latest Homebrew release. Install it, or set HOMEBREW_LATEST_RELEASE" >&2
    exit 2
  fi
  latest_release="$(gh api "repos/$repository/releases/latest" --jq .tag_name)"
fi

# ferment verifies bottles with the Sigstore keys built into it. Bottles signed
# after Sigstore changes them need a new ferment release.
trusted_root="crates/ferment-core/src/attestation/trusted_root.json"
if command -v gh >/dev/null 2>&1 &&
  ! gh api -H "Accept: application/vnd.github.raw" \
    "repos/$repository/contents/Library/Homebrew/attestation/trusted_root.json" |
    diff "$repo_root/$trusted_root" - >&2; then
  echo "Homebrew's Sigstore keys differ from $trusted_root. Copy Homebrew's file, run \`just test attestation\`, and release a new ferment."
  exit 1
fi

if [[ "$latest_release" == "$baseline_release" ]]; then
  echo "Homebrew baseline is current: $baseline_release ($release_commit)"
  echo "Parity was audited through: $parity_commit"
  exit 0
fi

echo "A newer Homebrew release is available."
echo "ferment baseline: $baseline_release"
echo "Latest Homebrew release: $latest_release"
echo "Review: https://github.com/$repository/compare/$parity_commit...$latest_release"
exit 1
