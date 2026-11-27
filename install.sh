#!/usr/bin/env bash
# Install claude-shield for the current user from this checkout: cargo builds the release program,
# which then installs itself. Options are passed through: --no-tools, --with-tools, --profile pro20|max100.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cargo_bin="$(command -v cargo || true)"
if [ -z "$cargo_bin" ]; then
  echo "claude-shield needs cargo, from Rust 1.89 or newer. Install it from https://rustup.rs, then run ./install.sh again." >&2
  exit 1
fi

echo "Building claude-shield with cargo, the first time takes a minute or two..."
"$cargo_bin" build --release --quiet --manifest-path "$here/Cargo.toml" --target-dir "$here/target" </dev/null
exec "$here/target/release/claude-shield" install --source "$here" "$@"
