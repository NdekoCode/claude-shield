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

build() {
  "$cargo_bin" build --release --quiet --manifest-path "$here/Cargo.toml" --target-dir "$here/target" </dev/null
}

# clack's timer indicator: "5s", then "1m 5s".
timer() {
  if [ "$1" -ge 60 ]; then
    printf '%sm %ss' $(($1 / 60)) $(($1 % 60))
  else
    printf '%ss' "$1"
  fi
}

# clack's spinner with its timer, until it is killed.
spin() {
  local index=0 started=$SECONDS frame tick=0.08 paint=1
  local -a frames=("◒" "◐" "◓" "◑")
  if [ "$TERM" = linux ]; then
    frames=("•" "o" "O" "0")
    tick=0.12
  fi
  if [ -n "${NO_COLOR:-}" ]; then
    paint=0
  fi
  while :; do
    frame="${frames[index % ${#frames[@]}]}"
    if [ "$paint" -eq 1 ]; then
      frame="$(printf '\033[38;5;173m%s\033[39m' "$frame")"
    fi
    printf '\r\033[2K%s  Building claude-shield with cargo [%s]' "$frame" "$(timer $((SECONDS - started)))"
    index=$((index + 1))
    sleep "$tick"
  done
}

# On a terminal, the spinner turns while cargo builds, as the skills CLI waits; cargo's output is
# kept aside and shown only when the build fails. cargo stays in the foreground: bash makes a
# background job ignore Ctrl-C, and cargo would then go on building after the script stopped.
# The subshell keeps the redirect off this shell, so the traps still write to the terminal.
spin_build() {
  local log spinner status=0
  log="$(mktemp "${TMPDIR:-/tmp}/claude-shield-build.XXXXXX")"
  spin &
  spinner=$!
  trap 'kill "$spinner" 2>/dev/null; printf "\r\033[2K"; rm -f "$log"' EXIT
  trap 'exit 130' INT
  trap 'exit 143' TERM
  ( build ) >"$log" 2>&1 || status=$?
  kill "$spinner" 2>/dev/null
  wait "$spinner" 2>/dev/null || true
  trap - EXIT INT TERM
  printf '\r\033[2K'
  if [ "$status" -ne 0 ]; then
    cat "$log" >&2
  fi
  rm -f "$log"
  return "$status"
}

if [ -t 1 ] && [ -n "${TERM:-}" ] && [ "$TERM" != dumb ]; then
  spin_build
else
  echo "Building claude-shield with cargo, the first time takes a minute or two..."
  build
fi
exec "$here/target/release/claude-shield" install --source "$here" "$@"
