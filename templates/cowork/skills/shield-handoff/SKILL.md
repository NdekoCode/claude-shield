---
name: shield-handoff
description: Write .claude-shield/HANDOFF.md so a new Cowork conversation can continue this work. Use before a long pause, or when the user wants to start clean without losing the thread.
---
Before we leave this conversation, write .claude-shield/HANDOFF.md in the folder we work in, for a new you who remembers nothing:

- The goal.
- What's done, and how you checked it.
- What we decided, and why.
- What didn't work, so nobody tries it again.
- The files you touched.
- The exact next step.

Tag every fact: "(verified: <command or file:line>)" when you checked it, "(unchecked)" when you only believe it.
Keep it under 60 lines and overwrite the previous handoff. Do not delete PLAN.md or DECISIONS.md: they carry over.
When the folder is a git repository, end the handoff with the output of `git status --short`.

Then tell the user in one line to open a new conversation on the same folder and to start it with: "Read .claude-shield/HANDOFF.md and continue."
