---
name: shield-unstuck
description: Break a loop when the same fix keeps failing. Use after three failed tries at the same problem, or when claude-shield reports a loop.
---
Stop. You've tried this three times and it's not working.
Don't write any more code.
Tell me what you think the problem is, in two lines.
List what you've tried, and why each one failed.
Give me three different ideas, not variations of the last one.
I'll pick one. Then go.

In a headless claude-shield run, write the same content under "## Blocked" in .claude-shield/HANDOFF.md, then end your turn. The user picks an idea from there.
