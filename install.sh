#!/usr/bin/env bash
# Commit release installer for Linux x86_64.
# Downloads the matching GitHub Release archive, verifies its SHA-256 checksum,
# and installs `commit` into ~/.local/bin (no sudo required).
set -euo pipefail

REPO="Bookinheaven/Commit"
TARGET="x86_64-unknown-linux-gnu"
INSTALL_DIR="${COMMIT_INSTALL_DIR:-${HOME}/.local/bin}"
VERSION="${COMMIT_VERSION:-}"
LOCAL_ARCHIVE=""
LOCAL_CHECKSUM=""

usage() {
  cat <<'EOF'
Usage: install.sh [OPTIONS]

Install Commit for Linux x86_64 from GitHub Releases (with SHA-256 verification).

Options:
  --version <tag>       Release tag to install (e.g. v0.2.0 or 0.2.0; default: latest)
  --install-dir <dir>   Destination directory (default: ~/.local/bin)
  --archive <path>      Install from a local .tar.gz release archive (offline)
  --checksum <path>     SHA-256 checksum file for --archive (default: <archive>.sha256)
  -h, --help            Show this help message

Environment variables:
  COMMIT_VERSION        Same as --version
  COMMIT_INSTALL_DIR    Same as --install-dir
EOF
}

die() {
  echo "Error: $*" >&2
  exit 1
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --version)
      [[ $# -ge 2 ]] || die "--version requires a value"
      VERSION="$2"
      shift 2
      ;;
    --install-dir)
      [[ $# -ge 2 ]] || die "--install-dir requires a value"
      INSTALL_DIR="$2"
      shift 2
      ;;
    --archive)
      [[ $# -ge 2 ]] || die "--archive requires a value"
      LOCAL_ARCHIVE="$2"
      shift 2
      ;;
    --checksum)
      [[ $# -ge 2 ]] || die "--checksum requires a value"
      LOCAL_CHECKSUM="$2"
      shift 2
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

os="$(uname -s)"
arch="$(uname -m)"
if [[ "${os}" != "Linux" ]]; then
  die "this installer supports Linux x86_64 only (detected OS: ${os}). On Windows, use install.ps1."
fi
if [[ "${arch}" != "x86_64" ]]; then
  die "this installer supports x86_64 only (detected architecture: ${arch}). Build from source with: cargo install --path . --locked"
fi

command -v tar >/dev/null 2>&1 || die "tar is required"
command -v install >/dev/null 2>&1 || die "install (coreutils) is required"
if command -v sha256sum >/dev/null 2>&1; then
  SHA_CMD=(sha256sum)
elif command -v shasum >/dev/null 2>&1; then
  SHA_CMD=(shasum -a 256)
else
  die "sha256sum or shasum is required to verify the release checksum"
fi

tmp_dir="$(mktemp -d)"
trap 'rm -rf "${tmp_dir}"' EXIT

if [[ -n "${LOCAL_ARCHIVE}" ]]; then
  [[ -f "${LOCAL_ARCHIVE}" ]] || die "archive not found: ${LOCAL_ARCHIVE}"
  if [[ -z "${LOCAL_CHECKSUM}" ]]; then
    LOCAL_CHECKSUM="${LOCAL_ARCHIVE}.sha256"
  fi
  [[ -f "${LOCAL_CHECKSUM}" ]] || die "checksum file not found: ${LOCAL_CHECKSUM}"
  archive_name="$(basename "${LOCAL_ARCHIVE}")"
  archive_path="${tmp_dir}/${archive_name}"
  checksum_path="${tmp_dir}/${archive_name}.sha256"
  cp "${LOCAL_ARCHIVE}" "${archive_path}"
  cp "${LOCAL_CHECKSUM}" "${checksum_path}"
else
  command -v curl >/dev/null 2>&1 || die "curl is required to download release archives"
  if [[ -z "${VERSION}" ]]; then
    echo "Resolving latest release for ${REPO}..."
    VERSION="$(
      curl -fsSL "https://api.github.com/repos/${REPO}/releases/latest" \
        | sed -n 's/^[[:space:]]*"tag_name":[[:space:]]*"\([^"]*\)".*/\1/p' \
        | head -n 1
    )"
    [[ -n "${VERSION}" ]] || die "could not determine latest release tag; pass --version <tag> explicitly"
  fi
  case "${VERSION}" in
    v*) tag="${VERSION}" ;;
    *) tag="v${VERSION}" ;;
  esac

  archive_name="commit-${tag}-${TARGET}.tar.gz"
  base_url="https://github.com/${REPO}/releases/download/${tag}"
  archive_path="${tmp_dir}/${archive_name}"
  checksum_path="${tmp_dir}/${archive_name}.sha256"

  echo "Downloading ${archive_name}..."
  curl -fsSL -o "${archive_path}" "${base_url}/${archive_name}" \
    || die "failed to download ${base_url}/${archive_name}"
  curl -fsSL -o "${checksum_path}" "${base_url}/${archive_name}.sha256" \
    || die "failed to download ${base_url}/${archive_name}.sha256"
fi

echo "Verifying SHA-256 checksum..."
expected_hash="$(awk '{print tolower($1); exit}' "${checksum_path}")"
[[ -n "${expected_hash}" ]] || die "checksum file is empty or malformed"
actual_hash="$("${SHA_CMD[@]}" "${archive_path}" | awk '{print tolower($1)}')"
if [[ "${actual_hash}" != "${expected_hash}" ]]; then
  die "SHA-256 mismatch! expected=${expected_hash} actual=${actual_hash}"
fi
echo "Checksum verified (${actual_hash})."

extract_dir="${tmp_dir}/extract"
mkdir -p "${extract_dir}"
tar -C "${extract_dir}" -xzf "${archive_path}"

bin_path="$(find "${extract_dir}" -type f -name commit | head -n 1)"
[[ -n "${bin_path}" ]] || die "archive did not contain a 'commit' binary"

mkdir -p "${INSTALL_DIR}"
install -m 0755 "${bin_path}" "${INSTALL_DIR}/commit"
echo "Installed Commit to ${INSTALL_DIR}/commit"

"${INSTALL_DIR}/commit" --version

case ":${PATH}:" in
  *":${INSTALL_DIR}:"*)
    resolved="$(command -v commit || true)"
    if [[ -n "${resolved}" && "${resolved}" != "${INSTALL_DIR}/commit" ]]; then
      echo "Warning: 'commit' on PATH currently resolves to ${resolved} (shadows ${INSTALL_DIR}/commit)." >&2
      echo "Remove the legacy launcher or put ${INSTALL_DIR} earlier in PATH." >&2
    fi
    ;;
  *)
    echo ""
    echo "Add ${INSTALL_DIR} to your PATH to run 'commit' from anywhere:"
    echo "  export PATH=\"${INSTALL_DIR}:\$PATH\""
    ;;
esac
