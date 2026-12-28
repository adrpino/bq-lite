#!/usr/bin/env bash
# Compares the engine benchmarks of this checkout with a branch, as CI does:
#   scripts/bench-compare.sh [base_ref] [name...]   (default: main, all benchmarks)
set -euo pipefail
cd "$(dirname "${BASH_SOURCE[0]}")/.."

BASE_REF="${1:-main}"
shift || true
OUT_DIR="$(mktemp -d)"
trap 'rm -rf "$OUT_DIR"' EXIT

./.github/scripts/build-benches.sh "$BASE_REF" "$OUT_DIR"
python3 .github/scripts/compare_benches.py "$OUT_DIR/base" "$OUT_DIR/head" "$@"
