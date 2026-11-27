# Security policy

## Reporting a vulnerability

Please report security problems privately through GitHub: open the **Security** tab of this repository and click **Report a vulnerability**. Do not open a public issue or pull request for it.

Include what you found, the steps to reproduce it, and the version or commit you tested. You will get an answer as soon as possible, and a fix is published before the details are made public.

Only the latest commit on `main` is supported.

## What claude-shield can touch

claude-shield runs on your machine with your user's rights. Knowing its reach helps you judge a report:

- The install writes `~/.claude-shield/` (the program, its config, settings backups, session state and the savings history), a link at `~/.local/bin/claude-shield`, three skills under `~/.claude/skills/` and two agents under `~/.claude/agents/`.
- It adds hook entries to `~/.claude/settings.json`, plus model and quiet settings only where you have no value yet. It takes a backup before every write, and uninstall puts your values back.
- The hooks run on Claude Code events of your sessions. They read the hook input and the session transcript on disk, and they can deny a tool call or add text to the context. The program makes no network requests itself.
- claude-shield itself never writes `~/.claude/CLAUDE.md` and never changes your permission rules. If you accept them, rtk writes `~/.claude/RTK.md` and an `@RTK.md` line in `~/.claude/CLAUDE.md`, and graphify adds a line for its skill there. The uninstall leaves those tools and their lines in place, and prints each tool's own removal command.
- Companion tools (rtk, graphify, caveman) are installed only through a package manager and only after you agree. No downloaded script is ever run.
- `claude-shield update` runs `git pull --ff-only` in the checkout you installed from, then builds it with cargo.
- The headless commands start `claude -p` sessions in your project with the permission mode from `run.permission_mode`. claude-shield itself never commits, pushes or deletes anything outside `.claude-shield/`, and the session prompts tell Claude to leave irreversible actions, such as a push, to you.
