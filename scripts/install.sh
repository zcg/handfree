#!/bin/sh
# Install handfree on Linux or macOS.
#
#   curl -fsSL https://raw.githubusercontent.com/OWNER/handfree/main/scripts/install.sh | sh
#
# Environment:
#   HANDFREE_REPO     GitHub repository, default zcg/handfree
#   HANDFREE_VERSION  a tag such as v0.1.0, default the latest release
#   HANDFREE_PREFIX   install under here, default ~/.local (binary in <prefix>/bin)
#   HANDFREE_NO_PATH  set to 1 to leave the shell profiles alone
set -eu

REPO="${HANDFREE_REPO:-zcg/handfree}"
PREFIX="${HANDFREE_PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"

say() { printf '%s\n' "$*"; }
die() { printf 'install: %s\n' "$*" >&2; exit 1; }

need() { command -v "$1" >/dev/null 2>&1 || die "need $1"; }

case "$(uname -s)" in
  Linux)  os=linux;  ext=tar.gz ;;
  Darwin) os=macos;  ext=tar.gz ;;
  *) die "unsupported system: $(uname -s); this script covers Linux and macOS, use install.ps1 on Windows" ;;
esac

case "$(uname -m)" in
  x86_64|amd64)  arch=x64 ;;
  arm64|aarch64) arch=arm64 ;;
  *) die "unsupported machine: $(uname -m)" ;;
esac

name="$os-$arch"

# A release URL for either a tag or "latest".
if [ -n "${HANDFREE_VERSION:-}" ]; then
  version="${HANDFREE_VERSION#v}"
  base="https://github.com/$REPO/releases/download/v$version"
else
  base="https://github.com/$REPO/releases/latest/download"
  version=""
fi

asset="handfree-${version:+$version-}$name.$ext"
url="$base/$asset"
say "handfree for $name"

fetch() {
  if command -v curl >/dev/null 2>&1; then curl -fsSL "$1" -o "$2"
  elif command -v wget >/dev/null 2>&1; then wget -qO "$2" "$1"
  else die "need curl or wget"
  fi
}

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

say "  downloading $url"
fetch "$url" "$tmp/$asset" || die "download failed: $url"
fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || die "no checksums beside the release"

want="$(grep "  $asset\$" "$tmp/SHA256SUMS" | cut -d' ' -f1)"
[ -n "$want" ] || die "$asset is not listed in SHA256SUMS"
if command -v sha256sum >/dev/null 2>&1; then
  got="$(sha256sum "$tmp/$asset" | cut -d' ' -f1)"
else
  got="$(shasum -a 256 "$tmp/$asset" | cut -d' ' -f1)"
fi
[ "$want" = "$got" ] || die "checksum mismatch: expected $want, got $got"

tar xzf "$tmp/$asset" -C "$tmp"
[ -f "$tmp/handfree" ] || die "the archive held no handfree binary"

mkdir -p "$BIN_DIR"
install -m 0755 "$tmp/handfree" "$BIN_DIR/handfree" 2>/dev/null \
  || { cp "$tmp/handfree" "$BIN_DIR/handfree" && chmod 0755 "$BIN_DIR/handfree"; }
say "  installed $BIN_DIR/handfree"

# The PATH line goes in one marked block, so running this again cannot duplicate it.
if [ "${HANDFREE_NO_PATH:-0}" != 1 ]; then
  line="export PATH=\"$BIN_DIR:\$PATH\""
  case "${SHELL:-}" in
    */zsh) rc="$HOME/.zshrc" ;;
    */bash) rc="$HOME/.bashrc" ;;
    *) rc="$HOME/.profile" ;;
  esac
  [ -f "$rc" ] || : > "$rc"
  if ! grep -q '^# >>> handfree >>>' "$rc" 2>/dev/null; then
    {
      printf '\n# >>> handfree >>>\n'
      printf '%s\n' "$line"
      printf '# <<< handfree <<<\n'
    } >> "$rc"
    say "  added $BIN_DIR to PATH in $rc"
    say "  open a new terminal, or run: . \"$rc\""
  elif ! printf '%s' ":$PATH:" | grep -q ":$BIN_DIR:"; then
    say "  $BIN_DIR is in $rc; this shell needs: . \"$rc\""
  fi
fi

say ""
say "Next:  handfree --help          start a session:  handfree"
say "Sign in with an API key:         handfree login deepseek"
say "or with a ChatGPT plan:          handfree login"
