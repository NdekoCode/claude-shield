# claude-shield in Cowork

Cowork, in the Claude desktop app, does not read `~/.claude`, so the install does not reach it. `claude-shield cowork-plugin` builds a plugin for Cowork with the parts of claude-shield that are plain text: the rules, the skills and the agents. The plugin is called `shield`, because plugin names that start with `claude-` are reserved.

## What the plugin brings

A SessionStart hook prints the rules each time a session starts, whatever the reason, so a resumed conversation gets them again. Cowork gets six rules: the first five session rules of claude-shield (answers, autonomy, plans, cheap helpers, small output) and one more:

> After three failed tries at the same fix, stop and follow the shield-unstuck skill.

[how-it-works.md](how-it-works.md#session-rules) explains each rule.

The skills `shield-plan`, `shield-handoff` and `shield-unstuck`, and the agents `shield-scout` and `shield-builder`, are the same as in Claude Code, with one change. Cowork has no `/clear`, so its `shield-handoff` ends by telling you to open a new conversation on the same folder and to start it with "Read .claude-shield/HANDOFF.md and continue." It also asks Claude to end the handoff with the output of `git status --short` when the folder is a git repository, since no claude-shield program appends the facts from disk there.

## What it leaves out, and why

The plugin ships text and one shell script, and no claude-shield program. Everything that needs the program stays out:

- the loop breaker, which counts failures and compares errors;
- the context and cold-cache warnings, which read the session's transcript;
- the noisy-command guard;
- the project setup and the code map;
- headless runs and the savings estimate.

The rules that only make sense with the program are dropped too: the advisor rule, the rule about `/code-review`, `/ship` and `/btw`, and the two rules that answer claude-shield's context and loop reports. The extra rule above takes the place of the loop breaker: Claude keeps the count itself.

The plugin blocks nothing and cuts nothing. Its hook only prints the rules.

## Build and upload

```bash
claude-shield cowork-plugin
```

This writes the plugin folder `~/.claude-shield/cowork/shield/` and its zip, `~/.claude-shield/cowork/shield.zip`. `--out DIR` writes both into another folder. The command replaces an existing plugin folder only when it is empty or holds the `shield` plugin; any other folder stays as it is and the command stops.

The zip needs the `zip` program. Without it, the folder is still ready and the command prints the `zip` line to run yourself.

To upload it, open Customize in the Claude app, then Plugins, then Add, then Upload plugin, and pick the zip.

The plugin holds the text of the claude-shield version that built it. After each `claude-shield update`, run `claude-shield cowork-plugin` again and upload the new zip.

## In the Code tab

An uploaded plugin also loads in the app's Code tab. There its hook stays silent when claude-shield is installed on the same machine, because the install already sends the rules: the script checks for `~/.claude-shield/bin/claude-shield` or a `claude-shield` command on your PATH. The rules never arrive twice. Nothing silences the plugin's skills and agents, so the Code tab lists them twice: once under their own names, from the install, and once with the plugin's `shield:` prefix.

## The first reply

Cowork runs the plugin's hook when Claude runs its first command in a conversation. A reply that runs no command does not have the rules yet.

The rules about acting still arrive in time, since acting takes a command. The answer style of the first rule misses the replies before the first command.

## The project instructions fallback

To have the rules from the very first reply, or if they ever stop reaching Cowork, paste the content of `~/.claude-shield/cowork/shield/rules/cowork-rules.md` into the instructions of each Cowork project. Once the first command runs, the rules then appear twice in that conversation.

Back to the [README](../README.md).
