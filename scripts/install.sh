#!/usr/bin/env bash
set -euo pipefail

REPO="ep0ll/Quenix"
PREFIX="${PREFIX:-/usr/local}"
VERSION="${QUENIX_VERSION:-latest}"
FROM_SOURCE="${QUENIX_FROM_SOURCE:-0}"

usage() {
  cat <<'EOF'
Install Quenix (`quenixd` and `quenix-eval`).

Usage:
  install.sh [options]

Options:
  --prefix <DIR>      Installation prefix (default: /usr/local)
  --version <TAG>     Release tag to install (default: latest)
  --from-source       Clone and build from source with Cargo
  -h, --help          Show this help message

Environment variables:
  PREFIX              Same as --prefix
  QUENIX_VERSION      Same as --version
  QUENIX_FROM_SOURCE  Set to 1 to force building from source
EOF
}

while [[ $# -gt 0 ]]; do
  case "$1" in
    --prefix)
      PREFIX="$2"
      shift 2
      ;;
    --version)
      VERSION="$2"
      shift 2
      ;;
    --from-source)
      FROM_SOURCE=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option: $1" >&2
      usage >&2
      exit 1
      ;;
  esac
done

detect_target() {
  local os arch
  os="$(uname -s)"
  arch="$(uname -m)"
  case "${os}/${arch}" in
    Darwin/arm64|Darwin/aarch64) echo "aarch64-apple-darwin" ;;
    Darwin/x86_64)               echo "x86_64-apple-darwin" ;;
    Linux/x86_64)                echo "x86_64-unknown-linux-gnu" ;;
    Linux/aarch64|Linux/arm64)   echo "aarch64-unknown-linux-gnu" ;;
    *)                           echo "" ;;
  esac
}

install_binaries() {
  local src_dir="$1"
  local bin_dir="${PREFIX}/bin"
  if [[ -w "${PREFIX}" || ( ! -e "${PREFIX}" && -w "$(dirname "${PREFIX}")" ) ]]; then
    mkdir -p "${bin_dir}"
    install -m 0755 "${src_dir}/quenixd" "${bin_dir}/quenixd"
    install -m 0755 "${src_dir}/quenix-eval" "${bin_dir}/quenix-eval"
  else
    echo "Installing to ${bin_dir} (requires sudo)..."
    sudo mkdir -p "${bin_dir}"
    sudo install -m 0755 "${src_dir}/quenixd" "${bin_dir}/quenixd"
    sudo install -m 0755 "${src_dir}/quenix-eval" "${bin_dir}/quenix-eval"
  fi
  echo "Installed quenixd and quenix-eval to ${bin_dir}"
}

build_from_source() {
  if ! command -v cargo >/dev/null 2>&1; then
    echo "error: cargo is required to build Quenix from source (https://rustup.rs)" >&2
    exit 1
  fi
  local work_dir
  if [[ -f "./Cargo.toml" ]] && grep -q 'quenix-eval' "./Cargo.toml" 2>/dev/null; then
    echo "Building Quenix from local repository..."
    cargo build --release --bin quenixd --bin quenix-eval
    install_binaries "./target/release"
  else
    work_dir="$(mktemp -d)"
    trap 'rm -rf "${work_dir}"' EXIT
    echo "Cloning https://github.com/${REPO}.git ..."
    git clone --depth 1 --recurse-submodules --shallow-submodules \
      "https://github.com/${REPO}.git" "${work_dir}/Quenix"
    (
      cd "${work_dir}/Quenix"
      cargo build --release --bin quenixd --bin quenix-eval
      install_binaries "./target/release"
    )
  fi
}

try_release_install() {
  local target url tmp_dir archive
  target="$(detect_target)"
  if [[ -z "${target}" ]]; then
    return 1
  fi

  if [[ "${VERSION}" == "latest" ]]; then
    url="https://github.com/${REPO}/releases/latest/download/quenix-${target}.tar.gz"
  else
    url="https://github.com/${REPO}/releases/download/${VERSION}/quenix-${target}.tar.gz"
  fi

  tmp_dir="$(mktemp -d)"
  trap 'rm -rf "${tmp_dir}"' EXIT
  archive="${tmp_dir}/quenix.tar.gz"

  echo "Checking for prebuilt release: ${url}"
  if command -v curl >/dev/null 2>&1 && curl -fsSL "${url}" -o "${archive}"; then
    tar -xzf "${archive}" -C "${tmp_dir}"
    if [[ -x "${tmp_dir}/quenixd" && -x "${tmp_dir}/quenix-eval" ]]; then
      install_binaries "${tmp_dir}"
      return 0
    fi
  fi
  return 1
}

if [[ "${FROM_SOURCE}" == "1" ]]; then
  build_from_source
else
  if ! try_release_install; then
    echo "No prebuilt release found for this platform/version; falling back to source build..."
    build_from_source
  fi
fi

echo ""
echo "Quickstart:"
echo "  quenixd --listen-unix /tmp/quenixd.sock &"
echo "  quenix-eval --daemon-addr unix:///tmp/quenixd.sock --strict-sandbox --expr '1 + 2'"
