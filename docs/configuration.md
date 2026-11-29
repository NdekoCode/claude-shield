# Configuration

## Where the file lives

Every setting lives in `~/.claude-shield/config.json`. The install writes it with every key, and you can edit it with any text editor. When the `CLAUDE_SHIELD_HOME` variable is set, the whole `~/.claude-shield` folder moves there, this file included.

Most keys take effect at the next hook event or command. Three kinds of keys are copied into `~/.claude/settings.json` instead, so they take effect only when claude-shield writes that file:

- the `settings` of the active profile, at install and update where you have no value, and always at `claude-shield profile <name>` or `claude-shield install --profile <name>`;
- `quiet_settings`, at install and update where you have no value;
- `guards.noise_guard`, which decides at install and update whether the noise guard's hook entry is there.

## How it merges with the defaults

The defaults are compiled into the program from `templates/config.default.json`. Your file sits on top of them:

- A key missing from your file takes its default, at every level. A file that only holds `{"guards": {"noise_guard": "off"}}` gets every other key from the defaults.
- Keys the defaults do not know are kept as they are.
- A value of another type than the default is kept too. A command that reads it stops with a message that names the key, and the hook logs the error and stays silent.
- When the file is not valid JSON, the hooks run on the defaults. The commands (`run`, `doctor`, `profile` and the others) stop and name the file. The next `claude-shield install` or `update` replaces it with the defaults.
- Install and update write the merged result back. Keys that a new version adds then appear in your file with their defaults, and your values stay.

A profile you add yourself has no default to fill it, so give it every field.

## Example

This file raises the size at which an interactive session warns, keeps headless runs from running the tests after each session, and keeps archives for 60 days. Every other key comes from the defaults.

```json
{
  "guards": {
    "handoff_growth_tokens": 120000
  },
  "run": {
    "tests_between_sessions": false
  },
  "cleanup": {
    "archive_days": 60
  }
}
```

To switch profile, use `claude-shield profile <name>` rather than editing `profile` by hand: the command also writes the profile's model settings to `~/.claude/settings.json`.

## profile and profiles

`profile` names the active profile, `pro20` by default. It must be a key of `profiles`; any other name stops the commands with the list of known profiles. `claude-shield profile <name>` sets it.

`profiles` holds the profiles. Two ship with claude-shield:

| Profile | Main model | Advisor | Effort | Plan | Build | Review | Quick |
| --- | --- | --- | --- | --- | --- | --- | --- |
| `pro20` (default) | sonnet | opus | medium | opus, high | sonnet, medium | opus | haiku, low |
| `max100` | opusplan | fable | high | opus, high | sonnet, medium | opus | haiku, low |

`pro20` is made for Claude Pro ($20) and never uses Fable. `max100` is made for Claude Max ($100); there Fable only advises your own conversations, since headless sessions start with an empty `advisorModel`.

Each profile has these fields:

| Field | What it sets |
| --- | --- |
| `description` | The line `claude-shield profile` and `claude-shield doctor` show for the profile. |
| `settings.model` | Claude Code's `model` setting: the model of your own sessions. |
| `settings.advisorModel` | Claude Code's `advisorModel` setting: the advisor of your own sessions. |
| `settings.effortLevel` | Claude Code's `effortLevel` setting: the default effort of your own sessions. |
| `run.plan_model` | The model that writes and updates the plan, and builds `[hard]` steps. |
| `run.plan_effort` | The effort of the plan model. |
| `run.review_model` | The model of the plan review, the final review, `claude-shield ship` and the epic's final review. |
| `run.exec_model` | The model that builds `[normal]` steps and steps without a mark. |
| `run.exec_effort` | The effort of the build model. |
| `run.quick_model` | The model of `[simple]` steps, `claude-shield quick` and the small tasks `run` sends to quick mode. |
| `run.quick_effort` | The effort of the quick model. |

The `run` object inside a profile only holds models and efforts. It is separate from the top-level `run` group described below.

The `settings` keys go to `~/.claude/settings.json`. Install and update write them only where you have no value. `claude-shield profile <name>` and `claude-shield install --profile <name>` write them over your values. The value you had before claude-shield first changed a key is recorded, and `claude-shield uninstall` puts it back. Any other Claude Code setting you add under `settings` is handled the same way.

A model is any value Claude Code accepts for `--model`: an alias such as `haiku`, `sonnet`, `opus`, `opusplan` or `fable`, or a full model id. An effort is any value Claude Code accepts for `--effort`, such as `low`, `medium` or `high`. Both must be strings.

How a run picks the model of each piece of work:

| Work | Model | Effort |
| --- | --- | --- |
| The plan, and each update you ask for | `run.plan_model` | `run.plan_effort` |
| A build session of `[hard]` steps | `run.plan_model` | `run.plan_effort` |
| A build session of `[normal]` or unmarked steps | `run.exec_model` | `run.exec_effort` |
| A build session of `[simple]` steps, and `quick` | `run.quick_model` | `run.quick_effort` |
| A repair session | one level above the session before it; hard stays hard | that level's effort |
| The plan review, the final review, `ship` | `run.review_model` | high |
| The final review of a plan that had one or two open steps | `run.exec_model` | high |

The plan marks each step `[simple]`, `[normal]` or `[hard]` right after its number. Consecutive steps of one level share a session, and a fresh session starts where the level changes. A plan without marks runs every step on the build model.

When a session runs in plan mode (the final review and `ship` always do) and its model is the bare `haiku` alias, claude-shield passes the full Haiku model id. In plan mode Claude Code would otherwise run another model for that alias.

To add a profile, copy one under a new name in `profiles`, change its values, and run `claude-shield profile <name>`.

## quiet_settings

| Key | Default | Accepted values | What it changes |
| --- | --- | --- | --- |
| `quiet_settings.promptSuggestionEnabled` | `false` | `true`, `false` | Claude Code's prompt suggestions. `false` avoids the background requests they make. |
| `quiet_settings.awaySummaryEnabled` | `false` | `true`, `false` | Claude Code's away summary. `false` avoids the background requests it makes. |

These are Claude Code settings. Install and update copy each one into `~/.claude/settings.json` only where you have no value, and uninstall puts your settings back. `claude-shield doctor` warns when your value differs. To keep one of these features on, set it to `true` in your own `settings.json`: claude-shield never overwrites a value you already have there. Any other Claude Code setting you add here is handled the same way.

## guards

The guards watch interactive sessions through the hooks. [how-it-works.md](how-it-works.md) describes each one.

| Key | Default | Accepted values | What it changes |
| --- | --- | --- | --- |
| `guards.max_same_failures` | `3` | a whole number | The loop breaker trips when the same command, or the edit of the same file, fails this many times with the same error. |
| `guards.max_failures_in_a_row` | `5` | a whole number | The loop breaker also trips when this many tool calls fail in a row. Any success resets the count. |
| `guards.handoff_growth_tokens` | `90000` | a number of tokens | An interactive session warns once its context has grown this much since it started. A second warning comes at twice the growth. Headless runs use `run.session_growth_tokens` instead. |
| `guards.handoff_window_ratio` | `0.8` | a number between 0 and 1 | A session also warns when its context reaches this share of the point where Claude Code compacts. The second warning comes at this share plus 0.15, so 0.95 with the default. |
| `guards.context_window_tokens` | `0` | a whole number | `0` reads the window as Claude Code does. A number above 0 is used as the window as it is. |
| `guards.cold_cache_minutes` | `60` | a number of minutes | How long a conversation must sit idle before the cold-cache warning. |
| `guards.cold_cache_min_tokens` | `60000` | a number of tokens | The smallest context that gets the cold-cache warning. |
| `guards.noise_guard` | `"auto"` | `"auto"`, `"on"`, `"off"` | Whether noisy commands are sent back with a quieter version. |

When the loop breaker trips, Claude is told to stop, explain the problem and follow the `shield-unstuck` skill. A changed error starts the count again, and your own denials and interruptions never count.

With `guards.context_window_tokens` at `0`, the window comes from `CLAUDE_CODE_AUTO_COMPACT_WINDOW`, then from `autoCompactWindow` in the project's `.claude/settings.local.json`, the project's `.claude/settings.json` and your `~/.claude/settings.json`, capped at the model's context. With no window set, a 200k model's window is its context, and a model with the 1M context has no fixed point, so only the growth warning applies there. Claude Code compacts about 33,000 tokens below the window. A value of 33,000 or less in `guards.context_window_tokens` leaves no compaction point, which turns the share warning off.

The cold-cache warning appears when you come back to a large conversation after the prompt cache has expired: the next message re-reads everything at full price. It tells you to type `/clear` for another task or `/compact` for the same one.

`guards.noise_guard` works like this:

- `"on"` adds the PreToolUse hook on Bash, even with rtk installed.
- `"auto"` adds it only when rtk's hook is not in `~/.claude/settings.json`, since rtk already makes that output small.
- `"off"`, or any other value, leaves it out.

The hook entry changes at the next `claude-shield install` or `update`. `"off"` also takes effect at once, because the hook checks it. The guard denies a test, build or lint command, or a `git log` with no limit, when the command has no pipe, redirection or quiet flag. The reason it gives holds the quieter command: `set -o pipefail; <command> 2>&1 | tail -n 40`, with one line per diagnostic for cargo and `npx tsc`, or `git log --oneline -n 20`.

## project

| Key | Default | Accepted values | What it changes |
| --- | --- | --- | --- |
| `project.auto_init` | `true` | `true`, `false` | Whether each session sets the project or workspace up at start. |
| `project.graphify` | `"auto"` | `"auto"`, `"off"` | Whether claude-shield builds and refreshes the code map. |
| `project.graphify_refresh_hours` | `12` | a number of hours | At session start, a code map older than this is rebuilt in the background. |

With `project.auto_init` set to `false`, a session start creates no `.claude-shield/`, injects no project lines, starts no code map, and runs no age cleanup. `claude-shield init` still sets a folder up when you ask.

With `project.graphify` set to `"off"`, no code map is built or refreshed: not at session start, not after headless build sessions, not at `claude-shield done`. Any value other than `"off"` counts as on. The code map also needs graphify on your PATH, and `tools.graphify` set to `false` turns it off as well.

After each headless build session and at `claude-shield done`, the map is refreshed whatever its age. graphify reads again only the files that changed.

## run

These keys shape the headless commands: `run`, `quick`, `go`, `resume`, `ship` and `epic --run`.

| Key | Default | Accepted values | What it changes |
| --- | --- | --- | --- |
| `run.permission_mode` | `"auto"` | a mode Claude Code accepts for `--permission-mode` | The permission mode of headless sessions. The final review and `ship` always run in plan mode. |
| `run.max_rotations` | `12` | a whole number | A run allows this many build sessions plus one. Repair sessions come on top. |
| `run.session_growth_tokens` | `60000` | a number of tokens | A headless session is told to write a handoff and end once its context has grown this much. |
| `run.max_tool_calls_per_session` | `30` | a whole number | At this many tool calls, a headless session is told to finish its step and hand off. |
| `run.tool_call_grace` | `10` | a whole number | Past `run.max_tool_calls_per_session` plus this many calls, every tool call is denied except the ones that write the handoff. |
| `run.plan_review` | `true` | `true`, `false` | `false` skips the plan review. A plan with one or two open steps skips it anyway. |
| `run.final_review` | `true` | `true`, `false` | `false` skips the final review of `run`, `go`, `resume` and `epic --run`. `ship` always reviews. |
| `run.tests_between_sessions` | `true` | `true`, `false` | After each build session, claude-shield runs the detected test command of every repo the session changed. |
| `run.allowed_checks` | `false` | `true`, `false` | `true` lets build sessions run the detected test, build and lint commands without a permission prompt. |

At the session limit, the run stops and `claude-shield resume` continues it. Each change of step level starts a session that counts toward `run.max_rotations`.

Past the hard budget of tool calls, a session may still read files (Read, Glob, Grep), load a skill, and edit files inside `.claude-shield/`. That leaves it room to write its handoff with the `shield-handoff` skill.

With `run.tests_between_sessions` on, the red lines of the tests go to the next session, and a build that says it is done over red tests gets up to 2 repair sessions. An epic task whose plan is already done is tested again before it closes. Turn it off when the tests need a database or a service the run cannot start. With it off, no repair session runs.

`run.allowed_checks` passes `--allowedTools` rules such as `Bash(cargo test -q)` to build sessions only; plan and review sessions never get them. It matters most with `run.permission_mode` set to `acceptEdits`, where a session could not run `make -s test` without it. In `auto` mode, Claude Code's own check usually lets these commands run.

## prune

Tool pruning hides the MCP tools a repository's sessions never use. [how-it-works.md](how-it-works.md#tool-pruning-and-command-facts) describes it.

| Key | Default | Accepted values | What it changes |
| --- | --- | --- | --- |
| `prune.mode` | `"propose"` | `"propose"`, `"auto"`, `"off"` | `propose` names the rules once at session start and waits for `claude-shield prune apply`. `auto` writes them by itself once the repository's other sessions have been idle for an hour, or once the proposal has waited 24 hours. `off` neither proposes nor writes. |
| `prune.protect` | `[]` | a list of patterns | Tools never proposed. `*` matches any run of characters and `?` one character, so `mcp__github__*` keeps every tool of that server. |

Any other value of `prune.mode` reads as `propose`, so a typo never makes claude-shield write by itself. `claude-shield prune apply` works whatever the mode says. With `off`, sessions still register and are read while `facts.enabled` is true, so the evidence keeps growing, and the session start still names the rules in force.

## facts

| Key | Default | Accepted values | What it changes |
| --- | --- | --- | --- |
| `facts.enabled` | `true` | `true`, `false` | Whether claude-shield learns command facts and adds them to the start of each session. |

With `facts.enabled` false, nothing new is learned and no session gets a fact. With both `prune.mode` set to `off` and `facts.enabled` false, session starts register nothing, and those sessions never count, even after you turn a mechanism back on.

Both mechanisms also stay out of a repository when `project.auto_init` is false and its main checkout has no `.claude-shield/` folder yet, and while TokenEconomizer is on in Claude Code.

## cleanup

| Key | Default | Accepted values | What it changes |
| --- | --- | --- | --- |
| `cleanup.tmp_days` | `7` | a number of days | Files and folders in `.claude-shield/tmp/` older than this are deleted. |
| `cleanup.archive_days` | `30` | a number of days | Folders in `.claude-shield/archive/` older than this are deleted. |

The cleanup runs at session start, at most once a day per project, and only when `project.auto_init` is on. Archives stay while an epic is open, and closing the epic restarts the clock of every archive. Nothing outside `.claude-shield/` is ever deleted. `claude-shield done` empties `tmp/` whatever the age of its files.

## tools

| Key | Default | Accepted values | What it changes |
| --- | --- | --- | --- |
| `tools.rtk` | `true` | `true`, `false` | Whether the install offers rtk, which compresses command output. It installs with cargo at a pinned commit, then `rtk init --global --auto-patch` adds its hook to `~/.claude/settings.json`, writes `~/.claude/RTK.md` and adds an `@RTK.md` line to `~/.claude/CLAUDE.md`. |
| `tools.graphify` | `true` | `true`, `false` | Whether the install offers graphify, which builds the code map, through uv or pipx. `false` also turns the code map off. |
| `tools.caveman` | `true` | `true`, `false` | Whether the install offers caveman, which gives shorter answers and token tracking, through npm. |
| `tools.tokeneconomizer` | `true` | `true`, `false` | Whether the install offers TokenEconomizer, which hides the tools a repository never uses and redirects a session that loops. It is cloned at a pinned commit and added as a Claude Code plugin, and only a typed yes adds it, even with `--with-tools`: its loop judge makes billed model calls. |

A tool set to `false` is skipped by the install, even with `--with-tools`. These keys never remove a tool: the uninstall leaves the tools in place and prints how to remove each one. `claude-shield update --tools` upgrades graphify and caveman whenever they are installed, and moves a TokenEconomizer that claude-shield installed to its pinned commit.
