#!/usr/bin/env bash
# Builds the benchmarks for this checkout and for the base branch:
#   build-benches.sh <base_ref> <out_dir>   writes <out_dir>/head and <out_dir>/base
set -euo pipefail

BASE_REF="$1"
OUT_DIR="$2"
CORE="crates/bq_lite_core"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/target}"
mkdir -p "$OUT_DIR"

# build <checkout> <out_file>
build() {
  cargo bench --manifest-path "$1/Cargo.toml" -p bq-lite-core --bench engine_bench \
    --no-run --message-format=json > "$OUT_DIR/build.json"
  cp "$(jq -r 'select(.target.name? == "engine_bench") | .executable // empty' "$OUT_DIR/build.json" | tail -n 1)" "$2"
}

build . "$OUT_DIR/head"

git fetch --quiet --no-tags --depth=1 origin "$BASE_REF"
git worktree add --quiet --detach "$OUT_DIR/base-src" FETCH_HEAD
trap 'git worktree remove --force "$OUT_DIR/base-src"' EXIT

# The base branch runs the benchmarks of this checkout, so new ones get a time to compare with.
if [ ! -d "$OUT_DIR/base-src/$CORE/benches" ]; then
  cp "$CORE/Cargo.toml" "$OUT_DIR/base-src/$CORE/Cargo.toml"
  cp Cargo.lock "$OUT_DIR/base-src/Cargo.lock"
fi
mkdir -p "$OUT_DIR/base-src/$CORE/benches"
cp "$CORE/benches/engine_bench.rs" "$OUT_DIR/base-src/$CORE/benches/"
if ! build "$OUT_DIR/base-src" "$OUT_DIR/base"; then
  echo "The benchmarks do not compile on $BASE_REF: using its own" >&2
  git -C "$OUT_DIR/base-src" checkout --quiet -- "$CORE/benches"
  build "$OUT_DIR/base-src" "$OUT_DIR/base"
fi
