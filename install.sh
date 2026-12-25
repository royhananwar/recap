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

if [ "$(uname -s)" != "Darwin" ]; then
  echo "error: recap supports macOS in Phase 1 (detected $(uname -s))" >&2
  exit 1
fi

missing=""
command -v cargo >/dev/null 2>&1 || missing="$missing cargo"
command -v rustc >/dev/null 2>&1 || missing="$missing rustc"
command -v git   >/dev/null 2>&1 || missing="$missing git"
if [ -n "$missing" ]; then
  echo "error: missing required tools:$missing" >&2
  echo "Install Rust from https://rustup.rs and make sure git is available." >&2
  exit 1
fi

echo "Building recap (release)..."
(
  cd "$REPO_DIR"
  if [ -f Cargo.lock ]; then
    cargo build --release --locked
  else
    cargo build --release
  fi
)

BIN_SRC="$REPO_DIR/target/release/recap"
if [ ! -x "$BIN_SRC" ]; then
  echo "error: build finished but $BIN_SRC was not found" >&2
  exit 1
fi

mkdir -p "$INSTALL_DIR"
install -m 0755 "$BIN_SRC" "$INSTALL_DIR/recap"
BIN_DEST="$INSTALL_DIR/recap"

echo "Installed: $BIN_DEST ($("$BIN_DEST" --version))"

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
