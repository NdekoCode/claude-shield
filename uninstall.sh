#!/usr/bin/env bash
# Remove claude-shield and put your Claude Code settings back. Add --purge to delete ~/.claude-shield.
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
installed="${CLAUDE_SHIELD_HOME:-$HOME/.claude-shield}/bin/claude-shield"
built="$here/target/release/claude-shield"

if [ -x "$installed" ]; then
  exec "$installed" uninstall "$@"
fi
if [ -x "$built" ]; then
  exec "$built" uninstall "$@"
fi
echo "No claude-shield program found: $installed is missing and this checkout has no release build. Run \`cargo build --release\` here, then ./uninstall.sh again." >&2
exit 1
