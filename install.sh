#!/usr/bin/env bash
# save_audio_stream installer for Linux and macOS.
#
#   curl -fsSL https://raw.githubusercontent.com/andrewtheguy/save_audio_stream/main/install.sh | bash
#
# Downloads the release binary for this platform, verifies its SHA-256 against
# the digest GitHub publishes, and puts it in BINDIR. Run it again to upgrade.
#
# Usage: install.sh [RELEASE_TAG]
# Env:   BINDIR (default ~/.local/bin)
set -euo pipefail

name="save_audio_stream"
repo="andrewtheguy/${name}"
bindir="${BINDIR:-$HOME/.local/bin}"
tmp=""
trap '[ -z "$tmp" ] || rm -f "$tmp"' EXIT

die() { echo "error: $1" >&2; exit 1; }

fetch() {
  # fetch <url> -> stdout
  if command -v curl >/dev/null 2>&1; then curl -fsSL "$1"
  elif command -v wget >/dev/null 2>&1; then wget -qO- "$1"
  else die "need curl or wget"; fi
}

sha256() {
  if command -v sha256sum >/dev/null 2>&1; then sha256sum "$1"
  elif command -v shasum >/dev/null 2>&1; then shasum -a 256 "$1"
  else die "need sha256sum or shasum"; fi | cut -d' ' -f1
}

# In a function so a download of this script that is cut short runs nothing.
main() {
  local platform release json tag asset expected actual found
  case "$(uname -s)-$(uname -m)" in
    Linux-x86_64)  platform=linux-x86_64 ;;
    Linux-aarch64) platform=linux-arm64 ;;
    Darwin-arm64)  platform=macos-arm64 ;;
    *) die "no release binary for $(uname -s) $(uname -m)" ;;
  esac
  asset="${name}-${platform}"

  release=latest
  [ -z "${1:-}" ] || release="tags/$1"
  json="$(fetch "https://api.github.com/repos/${repo}/releases/${release}")" \
    || die "could not read release ${1:-latest} from GitHub"
  tag="$(sed -n 's/.*"tag_name": *"\([^"]*\)".*/\1/p' <<<"$json")"
  # The digest follows the name inside the asset's own entry.
  expected="$(awk -v asset="\"${asset}\"" '
    /"name":/ { mine = index($0, asset) }
    mine && /"digest":/ && match($0, /sha256:[0-9a-f]+/) { print substr($0, RSTART + 7, RLENGTH - 7) }
  ' <<<"$json")"
  [ -n "$expected" ] || die "release ${tag} has no ${asset}"

  echo ">> downloading ${asset} ${tag}"
  mkdir -p "$bindir"
  # Beside its destination, so the final step is a rename: a running copy keeps
  # the file it started from.
  tmp="$(mktemp "$bindir/.${name}.XXXXXX")"
  fetch "https://github.com/${repo}/releases/download/${tag}/${asset}" > "$tmp"
  actual="$(sha256 "$tmp")"
  [ "$actual" = "$expected" ] || die "checksum mismatch: expected ${expected}, got ${actual}"
  chmod 755 "$tmp"
  "$tmp" --version >/dev/null || die "the downloaded binary does not run on this machine"
  mv -f "$tmp" "$bindir/$name"
  tmp=""
  echo ">> installed $("$bindir/$name" --version) to $bindir/$name"

  found="$(command -v "$name" || true)"
  if [ -z "$found" ]; then
    echo ">> $bindir is not in your PATH; add it in your shell profile"
  elif [ "$found" != "$bindir/$name" ]; then
    echo ">> warning: your PATH finds another copy first: $found"
  fi
}

main "$@"
