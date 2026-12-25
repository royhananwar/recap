#!/usr/bin/env bash
# Remove the installed `recap` binary.
#
# Usage:
#   ./uninstall.sh [--prefix DIR] [--purge]
#
# By default only the binary in DIR is removed. Config (~/.config/recap) and
# collected data (~/.local/share/recap) are left untouched unless --purge is
# passed.
set -euo pipefail

INSTALL_DIR="${RECAP_INSTALL_DIR:-$HOME/.local/bin}"
PURGE=0

usage() {
  cat <<EOF
Usage: $(basename "$0") [--prefix DIR] [--purge]

Removes the recap binary from the install directory.

Options:
  -p, --prefix DIR   Install directory that holds the recap binary
                     (default: \$RECAP_INSTALL_DIR or ~/.local/bin)
      --purge        Also delete ~/.config/recap and ~/.local/share/recap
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
    --purge)
      PURGE=1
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

BIN_DEST="$INSTALL_DIR/recap"
if [ -e "$BIN_DEST" ]; then
  rm -f "$BIN_DEST"
  echo "Removed: $BIN_DEST"
else
  echo "Not installed at: $BIN_DEST (nothing to remove)"
fi

if [ "$PURGE" -eq 1 ]; then
  CONFIG_DIR="${RECAP_CONFIG_DIR:-$HOME/.config/recap}"
  DATA_DIR="${RECAP_DATA_DIR:-$HOME/.local/share/recap}"
  for dir in "$CONFIG_DIR" "$DATA_DIR"; do
    case "$dir" in
      ""|"/"|"$HOME")
        echo "error: refusing to purge unsafe path: '$dir'" >&2
        exit 1
        ;;
    esac
    if [ -e "$dir" ]; then
      rm -rf "$dir"
      echo "Purged: $dir"
    fi
  done
elif [ -d "$HOME/.config/recap" ] || [ -d "$HOME/.local/share/recap" ]; then
  echo "Kept config (~/.config/recap) and collected data (~/.local/share/recap)."
  echo "Use --purge to delete them as well."
fi
