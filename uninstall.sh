#!/usr/bin/env bash
# Commit uninstaller for Linux x86_64.
# Removes the Commit binary installed by install.sh without touching Ollama,
# downloaded models, or Git repositories. Configuration and checkpoints are
# preserved unless --purge is explicitly passed.
set -euo pipefail

INSTALL_DIR="${COMMIT_INSTALL_DIR:-${HOME}/.local/bin}"
CONFIG_DIR="${XDG_CONFIG_HOME:-${HOME}/.config}/commit"
STATE_DIR="${XDG_STATE_HOME:-${HOME}/.local/state}/commit"
PURGE=0
DRY_RUN=0

usage() {
  cat <<'EOF'
Usage: uninstall.sh [OPTIONS]

Uninstall Commit on Linux x86_64.

Options:
  --install-dir <dir>   Directory where `commit` was installed (default: ~/.local/bin)
  --purge               Also remove Commit configuration and checkpoint directories
  --dry-run             Show what would be removed without deleting anything
  -h, --help            Show this help message

Environment variables:
  COMMIT_INSTALL_DIR    Same as --install-dir
EOF
}

die() {
  echo "Error: $*" >&2
  exit 1
}

remove_path() {
  local target="$1"
  local label="$2"
  if [[ ! -e "${target}" && ! -L "${target}" ]]; then
    return 0
  fi
  if [[ "${DRY_RUN}" -eq 1 ]]; then
    echo "[dry-run] Would remove ${label}: ${target}"
  else
    rm -rf -- "${target}"
    echo "Removed ${label}: ${target}"
  fi
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --install-dir)
      [[ $# -ge 2 ]] || die "--install-dir requires a value"
      INSTALL_DIR="$2"
      shift 2
      ;;
    --purge)
      PURGE=1
      shift
      ;;
    --dry-run)
      DRY_RUN=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      die "unknown option: $1 (run with --help for usage)"
      ;;
  esac
done

bin_path="${INSTALL_DIR}/commit"
found=0

if [[ -e "${bin_path}" || -L "${bin_path}" ]]; then
  found=1
  remove_path "${bin_path}" "binary"
else
  echo "No Commit binary found at ${bin_path}."
fi

cargo_bin="${CARGO_HOME:-${HOME}/.cargo}/bin/commit"
if [[ "${cargo_bin}" != "${bin_path}" && -e "${cargo_bin}" ]]; then
  echo "Note: a Cargo-installed binary exists at ${cargo_bin}."
  echo "      To remove it, run: cargo uninstall commit"
fi

if [[ "${PURGE}" -eq 1 ]]; then
  remove_path "${CONFIG_DIR}" "config directory"
  remove_path "${STATE_DIR}" "checkpoint/state directory"
else
  echo "Preserved configuration (${CONFIG_DIR}) and checkpoints (${STATE_DIR}). Pass --purge to remove them."
fi

if [[ "${DRY_RUN}" -eq 0 && "${found}" -eq 1 ]]; then
  echo "Commit uninstalled. Ollama and downloaded models were not modified."
fi
