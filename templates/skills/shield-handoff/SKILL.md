---
name: shield-handoff
description: Write .claude-shield/HANDOFF.md so a fresh session can continue this work after /clear. Use before a long pause, when the user wants to start clean without losing the thread, or when a headless claude-shield run reports a large context or a used-up budget. In an interactive session a large context calls for /compact (same task) or /clear (another task), not for this skill.
---
Before we wipe this chat, write .claude-shield/HANDOFF.md for a new you who remembers nothing:

- The goal.
- What's done, and how you checked it.
- What we decided, and why.
- What didn't work, so nobody tries it again.
- The files you touched.
- The exact next step.

Tag every fact: "(verified: <command or file:line>)" when you checked it, "(unchecked)" when you only believe it.
Keep it under 60 lines and overwrite the previous handoff. Do not delete PLAN.md or DECISIONS.md: they carry over.
claude-shield appends the real git status under the handoff; trust that section over your memory.

Then:
- In a normal session, tell the user in one line to type /clear. The next session reads the handoff by itself.
- In a headless claude-shield run, end your turn now. The run restarts you from the handoff.
