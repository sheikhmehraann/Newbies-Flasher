#!/usr/bin/env bash
set -euo pipefail
SCRIPT_DIR="$(cd -- "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
REPO_ROOT="$(cd -- "${SCRIPT_DIR}/.." && pwd -P)"
export PATH="${REPO_ROOT}/bin:${PATH}"
exec "${REPO_ROOT}/bin/nf" download "$@"
