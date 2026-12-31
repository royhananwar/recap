#!/usr/bin/env bash
# Build and install the `recap` binary.
#
# Usage:
#   ./install.sh [--prefix DIR]
#
# DIR is the directory the `recap` binary is installed into.
# Default: $RECAP_INSTALL_DIR, or ~/.local/bin.
set -euo pipefail

REPO_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
INSTALL_DIR="${RECAP_INSTALL_DIR:-$HOME/.local/bin}"

usage() {
  cat <<EOF
Usage: $(basename "$0") [--prefix DIR]

Builds recap in release mode and installs the binary.

Options:
  -p, --prefix DIR   Install directory for the recap binary
                     (default: \$RECAP_INSTALL_DIR or ~/.local/bin)
  -h, --help         Show this help
EOF
}

while [ $# -gt 0 ]; do
  case "$1" in
    -p|--prefix)
      if [ $# -lt 2 ] || [ -z "${2:-}" ]; then
        echo "error: --prefix requires a directory" >&2
        exit 2
      fi
      INSTALL_DIR="$2"
      shift 2
      ;;
    --prefix=*)
      INSTALL_DIR="${1#--prefix=}"
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

case "$INSTALL_DIR" in
  "~"|"~/"*) INSTALL_DIR="$HOME/${INSTALL_DIR#\~/}" ;;
esac
INSTALL_DIR="${INSTALL_DIR%/}"
if [ -z "$INSTALL_DIR" ]; then
  echo "error: install directory must not be empty" >&2
  exit 2
fi

BLOOD_BIN="${BLOOD_BIN:-$(command -v blood 2>/dev/null || true)}"
if [ -z "$BLOOD_BIN" ] && [ -x "$HOME/.blood/bin/blood" ]; then
  BLOOD_BIN="$HOME/.blood/bin/blood"
fi
if [ -z "$BLOOD_BIN" ]; then
  echo "error: Blood toolchain not found. Install it: curl -fsSL https://blood-lang.org/install.sh | sh" >&2
  exit 1
fi

# Blood 0.0.28 needs Clang 17+ to link large functions (bsqlite, http, regex);
# Apple clang 16 from CommandLineTools emits an undefined `_inline-asm` symbol.
if [ -z "${BLOOD_CC:-}" ]; then
  XCODE_CLANG="/Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/bin/clang"
  if [ -x "$XCODE_CLANG" ]; then
    export BLOOD_CC="$XCODE_CLANG"
  else
    echo "warning: Xcode clang 17 not found; set BLOOD_CC to a Clang 17+ if the build fails to link" >&2
  fi
fi

echo "Building recap (Blood 0.0.28)..."
(
  cd "$REPO_DIR"
  "$BLOOD_BIN" build recap.main -o "$REPO_DIR/target/recap"
)

BIN_SRC="$REPO_DIR/target/recap"
if [ ! -x "$BIN_SRC" ]; then
  echo "error: build finished but $BIN_SRC was not found" >&2
  exit 1
fi

mkdir -p "$INSTALL_DIR"
install -m 0755 "$BIN_SRC" "$INSTALL_DIR/recap"
BIN_DEST="$INSTALL_DIR/recap"

echo "Installed: $BIN_DEST ($("$BIN_DEST" --version 2>/dev/null || echo "recap"))"

# Warn when another `recap` earlier on PATH would shadow this install.
case ":$PATH:" in
  *":$INSTALL_DIR:"*)
    RESOLVED="$(command -v recap 2>/dev/null || true)"
    if [ -n "$RESOLVED" ] && [ "$RESOLVED" != "$BIN_DEST" ]; then
      echo
      echo "warning: '$RESOLVED' appears earlier on your PATH and shadows this install."
      echo "         Remove it (e.g. 'cargo uninstall recap') or put $INSTALL_DIR first in PATH."
    fi
    ;;
  *)
    echo
    echo "note: $INSTALL_DIR is not on your PATH. Add it with:"
    echo "      export PATH=\"$INSTALL_DIR:\$PATH\""
    ;;
esac

if [ -t 1 ] && [ -z "${RECAP_SKIP_DOCTOR:-}" ]; then
  echo
  "$BIN_DEST" doctor || true
fi
