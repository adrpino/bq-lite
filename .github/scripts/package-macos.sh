#!/usr/bin/env bash
# Builds the Apple Silicon archive and its checksum in target/distrib/.
set -euo pipefail

target=aarch64-apple-darwin
name=bq-lite-server-$target
out=target/distrib

rustup target add "$target"
cargo build --locked --profile dist --package bq-lite-server --target "$target"

rm -rf "${out:?}/$name"
mkdir -p "$out/$name"
cp "target/$target/dist/bq-lite-server" README.md LICENSE "$out/$name/"
cd "$out"
tar -cJf "$name.tar.xz" "$name"
shasum -a 256 -b "$name.tar.xz" > "$name.tar.xz.sha256"
