#!/usr/bin/env bash
# Install recap from a prebuilt GitHub Release, or build from source.
#
# Usage:
#   curl -fsSL https://raw.githubusercontent.com/royhananwar/recap/main/install.sh | bash
#   ./install.sh --from-source [--prefix DIR]
#
# Environment: RECAP_INSTALL_DIR, RECAP_VERSION, RECAP_SKIP_SETUP=1,
#              RECAP_REPO_URL (release repo override), RECAP_BASE_URL (release download base).
set -euo pipefail

REPO_URL="${RECAP_REPO_URL:-https://github.com/royhananwar/recap}"
INSTALL_DIR="${RECAP_INSTALL_DIR:-$HOME/.local/bin}"
VERSION="${RECAP_VERSION:-}"
FROM_SOURCE=0
NO_SETUP=0
ASSUME_YES=0
REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")" 2>/dev/null && pwd || true)"

usage() {
  cat <<EOF
Usage: install.sh [options]

Installs the recap binary. Downloads the matching prebuilt release by default;
use --from-source to build from a checkout with the Blood toolchain.

Options:
      --version VER    Install a specific version (default: latest release)
  -p, --prefix DIR     Install directory (default: \$RECAP_INSTALL_DIR or ~/.local/bin)
      --from-source    Build and install from the current checkout instead
      --no-setup       Do not offer to run 'recap setup' after installing
      --yes            Non-interactive: run 'recap setup --yes' after installing
  -h, --help           Show this help
EOF
}

die() { echo "error: $*" >&2; exit 1; }

while [ $# -gt 0 ]; do
  case "$1" in
    --version)
      [ $# -ge 2 ] && [ -n "${2:-}" ] || die "--version requires a version"
      VERSION="${2#v}"; shift 2 ;;
    --version=*) VERSION="${1#--version=}"; VERSION="${VERSION#v}"; shift ;;
    -p|--prefix)
      [ $# -ge 2 ] && [ -n "${2:-}" ] || die "--prefix requires a directory"
      INSTALL_DIR="$2"; shift 2 ;;
    --prefix=*) INSTALL_DIR="${1#--prefix=}"; shift ;;
    --from-source) FROM_SOURCE=1; shift ;;
    --no-setup) NO_SETUP=1; shift ;;
    --yes|-y) ASSUME_YES=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) echo "error: unknown argument: $1" >&2; usage >&2; exit 2 ;;
  esac
done

case "$INSTALL_DIR" in
  "~"|"~/"*) INSTALL_DIR="$HOME/${INSTALL_DIR#\~/}" ;;
esac
INSTALL_DIR="${INSTALL_DIR%/}"
[ -n "$INSTALL_DIR" ] || die "install directory must not be empty"

[ -n "${RECAP_SKIP_SETUP:-}" ] && NO_SETUP=1

detect_target() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "$os" in
    Darwin)
      case "$arch" in
        arm64) echo "darwin-arm64" ;;
        *) die "unsupported macOS architecture: $arch (only Apple Silicon / arm64 builds are available; build from source with --from-source)" ;;
      esac
      ;;
    Linux)
      case "$arch" in
        x86_64|amd64) echo "linux-x86_64" ;;
        aarch64|arm64) echo "linux-aarch64" ;;
        *) die "unsupported Linux architecture: $arch (x86_64 and aarch64 builds are available)" ;;
      esac
      ;;
    *) die "unsupported operating system: $os (macOS and Linux are supported)" ;;
  esac
}

fetch() {
  local url="$1" out="$2"
  if command -v curl >/dev/null 2>&1; then
    curl -fsSL --retry 3 -o "$out" "$url"
  elif command -v wget >/dev/null 2>&1; then
    wget -qO "$out" "$url"
  else
    die "curl or wget is required"
  fi
}

sha256_of() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$1" | awk '{print $1}'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$1" | awk '{print $1}'
  else
    die "sha256sum or shasum is required to verify the download"
  fi
}

resolve_latest_version() {
  local url tag
  url="$REPO_URL/releases/latest"
  if command -v curl >/dev/null 2>&1; then
    tag="$(curl -fsSLI -o /dev/null -w '%{url_effective}' "$url" 2>/dev/null || true)"
    tag="${tag##*/}"
  else
    tag="$(wget -qO- "$url" 2>/dev/null | grep -o '"tag_name"[^"]*"[^"]*"' | head -1 | sed 's/.*"\(v[^"]*\)"$/\1/' || true)"
  fi
  case "$tag" in
    v[0-9]*) echo "${tag#v}" ;;
    *) die "could not determine the latest recap release (pass --version X.Y.Z)" ;;
  esac
}

install_prebuilt() {
  local target asset base tmp actual expected
  target="$(detect_target)"
  if [ -z "$VERSION" ]; then
    VERSION="$(resolve_latest_version)"
  fi
  asset="recap-${VERSION}-${target}.tar.gz"
  base="${RECAP_BASE_URL:-$REPO_URL/releases}"
  base="${base%/}/download/v${VERSION}"
  tmp="$(mktemp -d "${TMPDIR:-/tmp}/recap-install.XXXXXX")"
  # shellcheck disable=SC2064
  trap "rm -rf '$tmp'" EXIT

  echo "Downloading recap (${target})..."
  fetch "$base/SHA256SUMS" "$tmp/SHA256SUMS" || die "could not download SHA256SUMS from $base (no release published for this platform yet? try --from-source)"
  fetch "$base/$asset" "$tmp/$asset" || die "could not download $asset from $base"

  expected="$(awk -v f="$asset" '{n=$2; sub(/^\*/,"",n); if (n==f) print $1}' "$tmp/SHA256SUMS")"
  [ -n "$expected" ] || die "no checksum for $asset in SHA256SUMS"
  actual="$(sha256_of "$tmp/$asset")"
  if [ "$actual" != "$expected" ]; then
    die "checksum mismatch for $asset (expected $expected, got $actual)"
  fi

  tar -xzf "$tmp/$asset" -C "$tmp"
  [ -f "$tmp/recap" ] || die "downloaded archive did not contain a recap binary"
  mkdir -p "$INSTALL_DIR"
  install -m 0755 "$tmp/recap" "$INSTALL_DIR/recap"
}

install_from_source() {
  [ -f "$REPO_DIR/package.blood" ] && [ -d "$REPO_DIR/src" ] || \
    die "--from-source needs a recap checkout; git clone $REPO_URL && cd recap && ./install.sh --from-source"

  local blood_bin
  blood_bin="${BLOOD_BIN:-$(command -v blood 2>/dev/null || true)}"
  if [ -z "$blood_bin" ] && [ -x "$HOME/.blood/bin/blood" ]; then
    blood_bin="$HOME/.blood/bin/blood"
  fi
  [ -n "$blood_bin" ] || die "Blood toolchain not found. Install it: curl -fsSL https://blood-lang.org/install.sh | bash -s -- --version 0.0.30"

  if [ -z "${BLOOD_CC:-}" ]; then
    if [ "$(uname -s)" = "Darwin" ]; then
      local xcode_clang="/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang"
      if [ -x "$xcode_clang" ]; then
        export BLOOD_CC="$xcode_clang"
      else
        echo "warning: Xcode clang 17 not found; set BLOOD_CC to a Clang 17+ if the build fails to link" >&2
      fi
    elif command -v clang >/dev/null 2>&1; then
      export BLOOD_CC="$(command -v clang)"
    else
      die "clang not found or too old. Install Clang 16+ (18+ on arm64), e.g. 'sudo apt-get install clang', then retry."
    fi
  fi

  echo "Building recap from source (Blood 0.0.30)..."
  ( cd "$REPO_DIR" && "$blood_bin" build recap.main -o "$REPO_DIR/target/recap" ) || \
    die "build failed (Linux needs Clang 18+ on arm64 / 16+ on x86_64; macOS needs Xcode clang 17+)"
  [ -x "$REPO_DIR/target/recap" ] || die "build finished but target/recap was not found"
  mkdir -p "$INSTALL_DIR"
  install -m 0755 "$REPO_DIR/target/recap" "$INSTALL_DIR/recap"
}

if [ "$FROM_SOURCE" -eq 1 ]; then
  install_from_source
else
  install_prebuilt
fi

BIN_DEST="$INSTALL_DIR/recap"
echo "Installed: $BIN_DEST ($("$BIN_DEST" --version 2>/dev/null || echo "recap"))"

case ":$PATH:" in
  *":$INSTALL_DIR:"*)
    RESOLVED="$(command -v recap 2>/dev/null || true)"
    if [ -n "$RESOLVED" ] && [ "$RESOLVED" != "$BIN_DEST" ]; then
      echo
      echo "warning: '$RESOLVED' appears earlier on your PATH and shadows this install."
      echo "         Remove it or put $INSTALL_DIR first in PATH."
    fi
    ;;
  *)
    echo
    echo "note: $INSTALL_DIR is not on your PATH. Add it with:"
    echo "      export PATH=\"$INSTALL_DIR:\$PATH\""
    ;;
esac

if [ "$NO_SETUP" -eq 1 ]; then
  exit 0
fi

if [ "$ASSUME_YES" -eq 1 ]; then
  echo
  "$BIN_DEST" setup --yes || true
elif [ -t 1 ] && [ -r /dev/tty ]; then
  echo
  "$BIN_DEST" setup < /dev/tty || true
else
  echo
  echo "Next: run 'recap setup' to choose what to track."
fi
