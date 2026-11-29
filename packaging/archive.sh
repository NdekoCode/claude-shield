#!/bin/sh
# Usage: packaging/archive.sh <rust-target> [out-dir]
# Builds claude-shield for one target and packs it as <out-dir>/claude-shield-<target>.tar.gz
# (default out-dir: dist), a folder of the same name holding the program, LICENSE and README.md.
# Prints the archive's path.
set -eu

target="$1"
out="${2:-dist}"
here="$(cd "$(dirname "$0")/.." && pwd)"
name="claude-shield-$target"

cargo build --release --locked --quiet --manifest-path "$here/Cargo.toml" --target "$target"

stage="$(mktemp -d "${TMPDIR:-/tmp}/claude-shield-archive.XXXXXX")"
trap 'rm -rf "$stage"' EXIT
mkdir "$stage/$name"
cp "$here/target/$target/release/claude-shield" "$stage/$name/claude-shield"
chmod 755 "$stage/$name/claude-shield"
cp "$here/LICENSE" "$here/README.md" "$stage/$name/"

mkdir -p "$out"
# COPYFILE_DISABLE keeps macOS tar from adding ._ resource files next to each entry.
COPYFILE_DISABLE=1 tar -czf "$out/$name.tar.gz" -C "$stage" "$name"
echo "$out/$name.tar.gz"
