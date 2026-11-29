# Security policy

## Reporting a vulnerability

Please report security problems privately through GitHub: open the **Security** tab of this repository and click **Report a vulnerability**. Do not open a public issue or pull request for it.

Include what you found, the steps to reproduce it, and the version or commit you tested. You will get an answer as soon as possible, and a fix is published before the details are made public.

Only the latest commit on `main` is supported.

## What claude-shield can touch

claude-shield runs on your machine with your user's rights. Knowing its reach helps you judge a report:

- The install writes `~/.claude-shield/` (the program, its config, settings backups, session state, the savings history, and TokenEconomizer's clone when you add it), a link at `~/.local/bin/claude-shield`, three skills under `~/.claude/skills/` and two agents under `~/.claude/agents/`.
- It adds hook entries to `~/.claude/settings.json`, plus model and quiet settings only where you have no value yet. It takes a backup before every write, and uninstall puts your values back.
- The hooks run on Claude Code events of your sessions. They read the hook input and the transcripts of the repository's sessions on disk, and they can deny a tool call or add text to the context. The program makes no network requests itself.
- claude-shield itself never writes `~/.claude/CLAUDE.md`. If you accept them, rtk writes `~/.claude/RTK.md` and an `@RTK.md` line in `~/.claude/CLAUDE.md`, and graphify adds a line for its skill there. TokenEconomizer writes deny rules into each repository's `.claude/settings.local.json`. The uninstall leaves those tools and their changes in place, and prints each tool's own removal command.
- The only permission rules claude-shield changes are deny rules that hide unused MCP tools, in `permissions.deny` of a repository's `.claude/settings.local.json`. It writes them when you run `claude-shield prune apply`, or by itself when `prune.mode` is `auto`. It records each name before the write, only ever removes the names it recorded, and refuses a file git tracks or a symlink.
- Companion tools are added only after you agree. rtk, graphify and caveman come through a package manager, and no downloaded script is ever run. TokenEconomizer is cloned from https://github.com/microsoft/TokenEconomizer at a commit claude-shield pins, and Claude Code then runs its hooks, which call Python; only a typed yes adds it.
- `claude-shield update` runs `git pull --ff-only` in the checkout you installed from, then builds it with cargo.
- The headless commands start `claude -p` sessions in your project with the permission mode from `run.permission_mode`. claude-shield itself never commits, pushes or deletes anything outside `.claude-shield/`, and the session prompts tell Claude to leave irreversible actions, such as a push, to you.
