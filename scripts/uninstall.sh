#!/usr/bin/env bash
set -euo pipefail

PREFIX="${PREFIX:-/usr/local}"
BIN_DIR="${PREFIX}/bin"

remove_file() {
  local path="$1"
  if [[ ! -e "${path}" ]]; then
    echo "Not found: ${path} (skipping)"
    return
  fi
  if [[ -w "${BIN_DIR}" ]]; then
    rm -f "${path}"
  else
    sudo rm -f "${path}"
  fi
  echo "Removed: ${path}"
}

remove_file "${BIN_DIR}/quenixd"
remove_file "${BIN_DIR}/quenix-eval"
