#!/bin/sh
# shield plugin, SessionStart: prints the claude-shield rules for Cowork, on every source
# (startup, resume, clear, compact), since a resumed session may only see the latest one.
# Silent where the claude-shield CLI install runs, because its own hook already sends the
# rules there (a desktop Code tab session also loads account plugins).
# It blocks nothing and always exits 0.

installed="${CLAUDE_SHIELD_HOME:-$HOME/.claude-shield}/bin/claude-shield"
if [ -x "$installed" ]; then
  exit 0
fi
if command -v claude-shield >/dev/null 2>&1; then
  exit 0
fi

root="${CLAUDE_PLUGIN_ROOT:-$(dirname "$0")/..}"
cat "$root/rules/cowork-rules.md" 2>/dev/null
exit 0
