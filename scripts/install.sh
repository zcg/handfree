#!/bin/sh
# Install handfree on Linux or macOS.
#
#   curl -fsSL https://raw.githubusercontent.com/zcg/handfree/main/scripts/install.sh | sh
#
# It picks the archive for this machine, verifies it against the release's SHA256SUMS, installs the binary
# into a directory that is already on your PATH where it can, and adds one to your PATH when it cannot.
#
# Environment:
#   HANDFREE_REPO      GitHub repository, default zcg/handfree
#   HANDFREE_PREFIX    install under here, binary in <prefix>/bin (always wins over the PATH search)
#   HANDFREE_NO_PATH   set to 1 to leave shell profiles alone
#   HANDFREE_DRY_RUN   set to 1 to print the decision and stop before downloading
set -eu

REPO="${HANDFREE_REPO:-zcg/handfree}"
DRY="${HANDFREE_DRY_RUN:-0}"

say()  { printf '%s\n' "$*"; }
note() { printf '  %s\n' "$*"; }
die()  { printf 'install: %s\n' "$*" >&2; exit 1; }

# ---- this machine ------------------------------------------------------------------------------------- #

os="$(uname -s 2>/dev/null || echo unknown)"
case "$os" in
  Linux)  os=linux ;;
  Darwin) os=macos ;;
  *) die "unsupported system: $os — this script covers Linux and macOS; on Windows use install.ps1" ;;
esac

machine="$(uname -m 2>/dev/null || echo unknown)"
case "$machine" in
  x86_64|amd64|x64)        arch=x64 ;;
  arm64|aarch64|armv8*|armv9*) arch=arm64 ;;
  i386|i486|i586|i686|x86) die "32-bit x86 is not built; the releases are x64 and arm64" ;;
  *) die "unsupported machine: $machine" ;;
esac
# Apple silicon is the only macOS build: the Intel image is retired, so an Intel Mac builds from source.
if [ "$os" = macos ] && [ "$arch" = x64 ]; then
  die "no prebuilt binary for Intel Macs. Build it with: git clone https://github.com/$REPO && cd handfree && cargo build --release"
fi
name="$os-$arch"

# ---- where it goes ------------------------------------------------------------------------------------ #
# A directory already on PATH is the best home: nothing has to be edited afterwards. In order of preference:
# an explicit prefix, then a user-writable directory that is already on PATH, then ~/.local/bin (which is
# added to PATH below).

writable() { [ -d "$1" ] && [ -w "$1" ]; }

bin_dir=""
if [ -n "${HANDFREE_PREFIX:-}" ]; then
  bin_dir="$HANDFREE_PREFIX/bin"
  mkdir -p "$bin_dir" 2>/dev/null || die "cannot create $bin_dir"
  writable "$bin_dir" || die "$bin_dir is not writable; pick another HANDFREE_PREFIX"
else
  case ":$PATH:" in
    *":$HOME/.local/bin:"*) [ -d "$HOME/.local/bin" ] || mkdir -p "$HOME/.local/bin" 2>/dev/null || true ;;
  esac
  # Rust's own bin last: it is on PATH on most machines that have a toolchain, and CARGO_HOME moves it.
  cargo_bin=""
  if [ -n "${CARGO_HOME:-}" ] && [ -d "$CARGO_HOME/bin" ]; then
    cargo_bin="$CARGO_HOME/bin"
  elif [ -d "$HOME/.cargo/bin" ]; then
    cargo_bin="$HOME/.cargo/bin"
  fi
  for candidate in "$HOME/.local/bin" "$HOME/bin" "/usr/local/bin" "/opt/homebrew/bin" ${cargo_bin:+"$cargo_bin"}; do
    if writable "$candidate" && printf '%s' ":$PATH:" | grep -q ":$candidate:"; then
      bin_dir="$candidate"
      break
    fi
  done
  if [ -z "$bin_dir" ]; then
    bin_dir="$HOME/.local/bin"
    mkdir -p "$bin_dir" 2>/dev/null || die "cannot create $bin_dir"
    writable "$bin_dir" || die "$bin_dir is not writable"
  fi
fi

on_path=no
printf '%s' ":$PATH:" | grep -q ":$bin_dir:" && on_path=yes

say "handfree for $name"
note "install directory: $bin_dir$( [ "$on_path" = yes ] && printf ' (already on PATH)' )"

# `releases/latest/download` is a stable URL: the assets carry no version, so the newest release always resolves.
base="https://github.com/$REPO/releases/latest/download"
asset="handfree-$name.tar.gz"
note "asset: $asset (latest release)"

if [ "$DRY" = 1 ]; then
  say ""
  say "dry run: nothing downloaded, nothing installed"
  exit 0
fi

# ---- download and verify ------------------------------------------------------------------------------ #

fetch() {
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --retry 3 --proto '=https' "$1" -o "$2"
  elif command -v wget >/dev/null 2>&1; then
    wget -q --https-only -O "$2" "$1"
  else
    die "need curl or wget"
  fi
}

tmp="$(mktemp -d 2>/dev/null || mktemp -d -t handfree)"
trap 'rm -rf "$tmp"' EXIT

say "  downloading $base/$asset"
fetch "$base/$asset" "$tmp/$asset" || die "download failed: $base/$asset"
fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || die "the release has no SHA256SUMS"

want="$(awk -v f="$asset" '$2 == f { print $1; exit }' "$tmp/SHA256SUMS")"
[ -n "$want" ] || die "$asset is not listed in SHA256SUMS"
if command -v sha256sum >/dev/null 2>&1; then
  got="$(sha256sum "$tmp/$asset" | awk '{print $1}')"
elif command -v shasum >/dev/null 2>&1; then
  got="$(shasum -a 256 "$tmp/$asset" | awk '{print $1}')"
elif command -v openssl >/dev/null 2>&1; then
  got="$(openssl dgst -sha256 "$tmp/$asset" | awk '{print $NF}')"
else
  die "no sha256 tool (sha256sum, shasum or openssl) to verify the download"
fi
[ "$want" = "$got" ] || die "checksum mismatch for $asset: expected $want, got $got"
note "sha256 verified"

tar xzf "$tmp/$asset" -C "$tmp" || die "cannot unpack $asset"
[ -f "$tmp/handfree" ] || die "the archive held no handfree binary"

# ---- install ------------------------------------------------------------------------------------------ #

# Never leave a running binary half-replaced: rename into place.
install_binary() {
  name="$1"
  target="$bin_dir/$name"
  cp "$tmp/$name" "$bin_dir/.$name.new" || die "cannot write to $bin_dir"
  chmod 0755 "$bin_dir/.$name.new"
  mv -f "$bin_dir/.$name.new" "$target" || die "cannot replace $target"
  note "installed $target"
}

target="$bin_dir/handfree"
install_binary handfree
# The desktop window ships in the same archive since 0.4.0; an older release only has the core binary.
if [ -f "$tmp/handfree-gui" ]; then
  install_binary handfree-gui
fi

"$target" --version >/dev/null 2>&1 || note "warning: $target --version failed; the binary may not run here"

# ---- PATH --------------------------------------------------------------------------------------------- #

if [ "$on_path" = no ] && [ "${HANDFREE_NO_PATH:-0}" != 1 ]; then
  case "${SHELL:-}" in
    */zsh)  rc="$HOME/.zshrc" ;;
    */bash) rc="$HOME/.bashrc" ;;
    *)      rc="$HOME/.profile" ;;
  esac
  # macOS terminals start login shells, which do not read ~/.bashrc; ~/.profile is the one both do read.
  [ "$os" = macos ] && [ "$rc" = "$HOME/.bashrc" ] && rc="$HOME/.profile"

  line="export PATH=\"$bin_dir:\$PATH\""
  touched=no
  [ -f "$rc" ] || : > "$rc"
  if ! grep -q '^# >>> handfree >>>' "$rc" 2>/dev/null; then
    {
      printf '\n# >>> handfree >>>\n'
      printf '%s\n' "$line"
      printf '# <<< handfree <<<\n'
    } >> "$rc" && touched=yes
  fi
  if [ "$touched" = yes ]; then
    note "added $bin_dir to PATH in $rc"
  else
    note "$bin_dir is already in $rc"
  fi
  say ""
  say "Open a new terminal, or run this in the current one:"
  say "  . \"$rc\""
elif [ "$on_path" = yes ]; then
  note "$bin_dir was already on PATH — nothing to configure"
else
  note "PATH left alone (HANDFREE_NO_PATH=1); add $bin_dir yourself"
fi

# An older handfree earlier in PATH would shadow this one.
first="$(command -v handfree 2>/dev/null || true)"
if [ -n "$first" ] && [ "$first" != "$target" ] && [ "$on_path" = yes ]; then
  say ""
  note "note: '$first' comes first on your PATH; remove it to use $target"
fi

say ""
say "Next:  handfree --help          start a session:  handfree"
say "The desktop window:              handfree-gui"
say "Sign in with an API key:         handfree login deepseek"
say "or with a ChatGPT plan:          handfree login"
