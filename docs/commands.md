# Commands

Every command prints its help with `-h`. `claude-shield --version` prints the version.

The headless commands (`run`, `quick`, `go`, `resume`, `ship` and `epic --run`) start `claude -p` sessions, so the `claude` command in your terminal must be logged in. They work inside a git repository, or in a workspace: a folder outside any repository that holds git repos. Anywhere else they stop and say so.

How a run works end to end is in [how-it-works.md](how-it-works.md). Every setting named below is in [configuration.md](configuration.md).

| Command | What it does |
| --- | --- |
| `claude-shield install` | Installs or repairs claude-shield for this user. |
| `claude-shield uninstall` | Removes claude-shield and puts your settings back. |
| `claude-shield update` | Pulls, builds and reinstalls from the recorded checkout. |
| `claude-shield init` | Sets a project or workspace up now. |
| `claude-shield run` | Plans a task, asks you, then builds it in short fresh sessions. |
| `claude-shield quick` | Does a small task in one session on the cheapest model. |
| `claude-shield go` | Builds the existing `.claude-shield/PLAN.md`. |
| `claude-shield resume` | Continues from the handoff or the open plan. |
| `claude-shield ship` | Reviews your uncommitted changes, then tells you to type `/ship`. |
| `claude-shield done` | Archives the task memory and tidies up. |
| `claude-shield epic` | Opens, shows, closes or runs an epic that spans several tasks. |
| `claude-shield profile` | Lists the profiles or switches to one. |
| `claude-shield doctor` | Checks the install and shows where tokens leak. |
| `claude-shield prune` | Shows, hides or gives back the MCP tools a repository never uses. |
| `claude-shield facts` | Lists or forgets the command spellings learned in a repository. |
| `claude-shield savings` | Shows what claude-shield saved, as an estimate. |
| `claude-shield shell-init` | Prints the opt-in `claude "task"` shell function. |
| `claude-shield cowork-plugin` | Builds the `shield` plugin for Cowork. |

## install

```bash
claude-shield install [-h] [--no-tools | --with-tools] [--profile PROFILE] [--source SOURCE]
```

| Option | What it does |
| --- | --- |
| `--no-tools` | Adds none of the companion tools (rtk, graphify, caveman, TokenEconomizer). |
| `--with-tools` | Adds every companion tool that `tools.*` leaves on, without asking, except TokenEconomizer, which only a typed yes adds. |
| `--profile PROFILE` | Makes PROFILE the active profile and writes its model settings even where you already have values. |
| `--source SOURCE` | The checkout that `claude-shield update` pulls and builds later. Without it, the recorded checkout stays. |

With neither `--no-tools` nor `--with-tools`, the install asks about each tool on a terminal and adds none when there is no terminal to ask on. The two flags together are an error.

TokenEconomizer is offered only when git, `claude` and Python 3.10 or later are found, since its hooks do nothing without that Python. A yes clones it at the commit claude-shield pins into `~/.claude-shield/tools/TokenEconomizer`, then runs `claude plugin marketplace add` on that folder and `claude plugin install tokeneconomizer@tokeneconomizer`. A TokenEconomizer you added yourself, on or off, is left as it is.

`claude-shield install` copies the running program to `~/.claude-shield/bin/claude-shield` and links `~/.local/bin/claude-shield` to it. It writes the skills `shield-plan`, `shield-handoff` and `shield-unstuck` and the agents `shield-scout` and `shield-builder` into `~/.claude`. Then it adds its hook entries to `~/.claude/settings.json`, after a backup in `~/.claude-shield/backups/`. The hooks are SessionStart, UserPromptSubmit, PostToolUse, PostToolUseFailure and PreCompact, plus PreToolUse on Bash when the noise guard is on.

The profile's model settings and the quiet settings are written only where you have no value yet. A value you remove after an install stays removed when you install or update again. On a terminal, the install asks before it turns the profile's advisor on, since each advisor call is billed apart; a no is recorded in `installed.json`, so later installs leave the advisor off. With no terminal, or with `--profile`, it turns the advisor on without asking and says so in a warning, with `/advisor off` to turn it off. A first install on a terminal asks which profile to use, `pro20` or `max100`; with no terminal it takes `pro20`. A later install keeps the saved profile. An unknown profile name, or a `settings.json` that is not valid JSON, stops the install before anything changes.

You can run it again at any time to repair an install. It removes its own hook entries before it adds them, so they never pile up. Most people never type it: `./install.sh` builds the program with cargo and runs `claude-shield install --source <checkout>` for you, passing your options along.

## uninstall

```bash
claude-shield uninstall [-h] [--purge]
```

| Option | What it does |
| --- | --- |
| `--purge` | Also deletes `~/.claude-shield`: config, settings backups, session state and the savings history. TokenEconomizer's clone stays while Claude Code reads the plugin from it. |

`claude-shield uninstall` removes the hook entries it added, then puts back each settings key it set, key by key. A key you changed yourself since the install keeps your value. It also removes the skills, the agents, the program, the `~/.local/bin` link and `installed.json`.

Two things stay. Project folders named `.claude-shield/` keep your plans and decisions, and the companion tools stay installed, with a line on how to remove each one. The deny rules of tool pruning also stay in each repository's `.claude/settings.local.json`: run `claude-shield prune restore --all` before you uninstall to give those tools back. `./uninstall.sh` runs this command from the installed program, or from the checkout's build when the program is gone.

## update

```bash
claude-shield update [-h] [--tools]
```

| Option | What it does |
| --- | --- |
| `--tools` | Also updates graphify and caveman when they are installed, moves a TokenEconomizer that claude-shield installed to its pinned commit, and says where rtk stands. |

`claude-shield update` runs `git pull --ff-only` in the checkout you installed from, builds it with `cargo build --release`, and has the new program install itself with `--no-tools`. If the pull fails, it builds the files as they are. If the build fails, your installed program does not change. It stops with a message when cargo is missing or no checkout is recorded.

With `--tools`, graphify is upgraded with `uv tool upgrade graphifyy` and caveman with `npm install -g @caveman-ai/cli@latest`. rtk is never updated here. An rtk built by cargo at another commit gets the command that moves it to the one claude-shield pins, and one from Homebrew gets `brew upgrade rtk`. Claude Code reads TokenEconomizer straight from its marketplace folder, so when that folder is claude-shield's clone, `git fetch` and `git checkout --detach` of the pinned commit are the whole update; one read from another folder is left as is.

Your `config.json` keeps its values. Keys that a new version adds appear in it with their defaults.

## init

```bash
claude-shield init [-h] [path]
```

| Argument | What it does |
| --- | --- |
| `path` | The folder to set up. The current folder by default. |

Sessions set a project up on their own at start, so you only need `claude-shield init` to see what claude-shield detects, or to set a folder up before its first session. It prints the same project lines a session receives.

Inside a git repository it works on the repository root. It detects the stacks and their quiet test, build and lint commands, creates `.claude-shield/` (which git ignores), writes `.claude-shield/project.json`, and starts the code map in the background when graphify is installed.

A folder outside any repository that holds git repos one or two levels down is set up as a workspace. `.claude-shield/` goes at that folder only, with one entry per repo, and nothing is written into the repos. Any other folder is set up as a single project. Your home folder and the filesystem root are never set up, and a path that does not exist stops the command.

## run

```bash
claude-shield run [-h] [--yes] [--plan] task [task ...]
```

| Option | What it does |
| --- | --- |
| `task` | The task in words. The words are joined with spaces, so quotes are optional. |
| `--yes` | Approves the plan without asking. It also archives an unfinished earlier task without asking. |
| `--plan` | Always plans, even for a task that looks small. |

`claude-shield run` is the main headless command:

1. When `.claude-shield/` holds an earlier plan, it is archived first. An unfinished one is archived only if you type `archive`; `q` stops.
2. A small task goes to `claude-shield quick` with no plan. A task is small when it has at most 12 words, starts with rename, typo, format, reformat, bump, comment, reword, translate or sort, and holds no " and ".
3. The plan model writes `.claude-shield/PLAN.md` with numbered checkbox steps, each marked `[simple]`, `[normal]` or `[hard]`.
4. The review model appends a short review to the plan. A plan with one or two open steps skips it, and so does `run.plan_review` set to false.
5. You read the plan and answer. `go`, `g`, `yes`, `y` or `ok` builds it. `q`, `quit`, `stop`, `no`, `n` or an empty line stops and keeps the plan. Anything else is sent to the plan model as changes, and you see the new plan.
6. The build runs in fresh sessions, each on the model of its steps' level, and each ends with a handoff for the next. After each session, the tests of every repo it changed run, and red tests at the end get up to 2 repair sessions.
7. The review model reads the full diff; for a plan that had one or two open steps, the build model does. You see the review, the decisions log, the cost of every session and the savings estimate.

The run never commits, pushes or starts `/ship`. Type `/code-review` and `/ship` in Claude when the branch is ready. A plan you stopped at the question is built later with `claude-shield go`.

## quick

```bash
claude-shield quick [-h] task [task ...]
```

| Argument | What it does |
| --- | --- |
| `task` | The task in words. |

`claude-shield quick` runs one headless session on the profile's quick model and quick effort, with no plan and no review. The session is told to do the task directly and to log any reversible choice in `.claude-shield/DECISIONS.md`. You see its answer, its cost and the savings estimate. Use it for renames, typos and other changes that fit in a few tool calls.

## go

```bash
claude-shield go [-h]
```

`claude-shield go` builds the existing `.claude-shield/PLAN.md` with the same build loop as `run`: fresh sessions, tests between them, repairs and the final review. It skips planning and the plan review. Use it after you stopped a run at the approval question, or after you wrote or edited a plan yourself, for example with the `shield-plan` skill in a normal session. Without a `PLAN.md` it stops and points you to `claude-shield run`.

## resume

```bash
claude-shield resume [-h]
```

`claude-shield resume` picks up a build that stopped. When `.claude-shield/HANDOFF.md` exists, a fresh session starts from it. Otherwise, when `PLAN.md` still has open steps, a fresh session goes on from the plan and `DECISIONS.md`. Otherwise it says there is nothing to resume.

A run that stops after a session has started prints this command, together with `claude --resume <session id>` for the session it stopped in. Use it after Ctrl-C, after a question you answered with `q`, after the session limit, or after a failed step.

## ship

```bash
claude-shield ship [-h]
```

`claude-shield ship` reviews the uncommitted changes in one headless session on the review model, at high effort and in plan mode, so the review edits nothing. It reads `git diff HEAD` and the new files; in a workspace it reads every repo that changed. A very large diff is cut, and the review is told which files it did not see whole. You see the review and its cost, then the line that tells you to type `/ship` in Claude.

It never commits or pushes. With no changes it says there is nothing to review. `run.final_review` does not turn it off.

## done

```bash
claude-shield done [-h] [--force]
```

| Option | What it does |
| --- | --- |
| `--force` | Archives even if `PLAN.md` still has open steps. |

`claude-shield done` moves `PLAN.md`, `HANDOFF.md`, `EPIC_TASK.md`, `DECISIONS.md`, `history/` and `runs/` into a new folder of `.claude-shield/archive/`, named after the time and the plan's title. It empties `.claude-shield/tmp/`, refreshes the code map, and prints the task's decisions. Files in your repository that look like leftovers, such as `*.bak`, `*.orig` or `debug_*` files, are listed and left alone.

While plan steps are open it refuses and suggests `claude-shield resume`, unless you pass `--force`. While an epic is open, `DECISIONS.md` stays for the next task, a copy goes into the archive, and `EPIC.md` gets a line under `## Finished tasks`. Run it once the task's work is merged.

## epic

```bash
claude-shield epic [-h] [--close] [--run] [--yes] [key] [title ...]
```

| Option | What it does |
| --- | --- |
| `key` | The epic key, such as `PROJ-142`. With a key, the command opens an epic. |
| `title` | The words of the epic's title. |
| `--close` | Archives `EPIC.md` and `DECISIONS.md` together and closes the epic. |
| `--run` | Runs the open tasks of the epic's task list, one after another. |
| `--yes` | With `--run`: builds every plan without asking. |

An epic groups several tasks that share their decisions. `claude-shield epic PROJ-142 "Checkout revamp"` writes `.claude-shield/EPIC.md`. While it is open, every session is told to read `EPIC.md` and `DECISIONS.md` first, and `claude-shield done` keeps `DECISIONS.md` for the next task. With no argument, the command says which epic is open. A second epic cannot open while one is open.

`claude-shield epic --run` reads one `- [ ] task` line per task, in order, under `## Tasks` in `EPIC.md`. Each open task runs like `claude-shield run`, and each of its sessions is told which task it works on ("task 2 of 5"). A task that ends with green tests gets its line ticked and its memory archived, then the next one starts. The first task that does not finish stops the epic: a refused plan, a question for you, or tests still red after the repairs.

Type `claude-shield epic --run` again to go on. It continues the stopped task without a new plan. When that task's plan is already done, it runs its tests again and closes it only if they pass. Tasks inside an epic skip their own final review: one review of all the changes runs at the end, with the decisions and the cost of the whole epic.

`--run` takes no key or title, `--run` and `--close` do not go together, and `--yes` only goes with `--run`.

## profile

```bash
claude-shield profile [-h] [name]
```

| Argument | What it does |
| --- | --- |
| `name` | The profile to switch to. Without it, the command lists the profiles and marks the active one with `*`. |

Switching saves the name as `profile` in `config.json` and writes the profile's settings (`model`, `advisorModel`, `effortLevel`) to `~/.claude/settings.json`, after a backup. Your earlier values are overwritten, and the first value replaced for each key is recorded, so `claude-shield uninstall` puts it back. When the switch turns the advisor on, a warning says so, with `/advisor off` to turn it off. New sessions use the new profile, and headless runs read its plan, build, review and quick models. An unknown name changes nothing. The profiles are described in [configuration.md](configuration.md#profile-and-profiles).

## doctor

```bash
claude-shield doctor [-h]
```

`claude-shield doctor` prints one line per check, marked OK, WARN or FAIL:

- Claude Code is found, with its version.
- `config.json` and `settings.json` can be read, and the active profile exists.
- The installed version matches this program, the hook entries are there and not registered twice, and the installed program, skills, agents and `~/.local/bin` link are in place.
- The profile, the main model and the advisor. It warns when the advisor ranks below the main model, and when a quiet setting differs from `quiet_settings`. An advisor turned off is an OK line, with the command that turns it on.
- The companion tools, and whether rtk is connected to Claude Code. It warns when nothing trims long command output: neither rtk nor the noisy-command guard. With TokenEconomizer on, it warns when no Python 3.10 or later is found, since its hooks then do nothing, and when its catalog of Claude Code's tools is missing, with `/tokeneconomizer:toolprune refresh-catalog` to record it.
- Token leaks: more than 5 plugins on, tool search turned off, a session start above 50k tokens (read from your recent transcripts here), and any CLAUDE.md over the 200 lines Claude Code's docs advise.
- Tool pruning, in a git repository: how many rules claude-shield hides and proposes there. It warns when the newest session here with a reply has no tool list in its transcript. While TokenEconomizer is on, one OK line says claude-shield's tool pruning and command facts are off.
- The project: its stacks, its code map, a waiting handoff and the plan's progress. In a workspace, the number of repos.
- Hook errors logged in `~/.claude-shield/logs/hook-errors.log`, and the savings of the last 7 days.

It exits with 1 when any line is a FAIL. Run it after an install and whenever something looks off.

## prune

```bash
claude-shield prune [-h] [--all] [action] [rule ...]
```

| Option | What it does |
| --- | --- |
| `action` | `apply` hides the proposed tools now. `restore` gives hidden tools back. Without an action, the command shows what is hidden and what is proposed. |
| `rule` | With `restore`: the rules to give back. Without any, every rule claude-shield wrote in this repository. |
| `--all` | With `restore`: gives back every rule, in every repository. |

`claude-shield prune` works on the git repository of the current folder, from its main checkout or any of its worktrees. It lists the rules claude-shield hides there, then the rules it proposes, each with the tokens it costs on every request and the sessions and prompts behind it. How a tool gets proposed is in [how-it-works.md](how-it-works.md#tool-pruning-and-command-facts).

`claude-shield prune apply` writes the whole proposal into `permissions.deny` of the main checkout's `.claude/settings.local.json`, and into the current checkout's file when you run it in a worktree. It works whatever `prune.mode` says. The rules apply from the next session on. When it creates the file, it adds the file to `.git/info/exclude` unless git already ignores it. It refuses, with one line and no change, a file that is not a JSON object, a file git tracks, and a symlink.

`claude-shield prune restore` removes claude-shield's rules from the settings file of every checkout that `git worktree list` names, the copies the desktop app made included. A name claude-shield did not write is left alone, and the command exits with 1 when none of the names you gave is claude-shield's. A rule you give back is never proposed again in that repository. `--all` does the same in every repository where claude-shield wrote rules, listed in `~/.claude-shield/prune-repos.json`, and works from any folder.

Entries you wrote yourself under `allow` or `deny` are never touched. When a file is refused, its rules stay recorded and the command exits with 1: fix the file, then run the same command again.

While TokenEconomizer is on in Claude Code, `prune` and `prune apply` print one line and change nothing. `restore` and `restore --all` keep working.

## facts

```bash
claude-shield facts [-h] [action] [number]
```

| Option | What it does |
| --- | --- |
| `action` | `forget` drops a fact for good. Without an action, the command lists the facts learned in this repository. |
| `number` | With `forget`: the fact's number in the list. |

`claude-shield facts` numbers the command facts learned in the git repository of the current folder, in the order they became active. Each session there starts with the first ones that fit: 4 facts and 600 characters at most, header included. A last line says so when `facts.enabled` is false.

`claude-shield facts forget <number>` drops that fact for good: claude-shield never learns it again in this repository, even when more sessions show the same repair. A fact can retire between two commands and shift the numbers, so list the facts again before you forget one.

While TokenEconomizer is on in Claude Code, both print one line and change nothing.

## savings

```bash
claude-shield savings [-h] [--explain] [--days DAYS]
```

| Option | What it does |
| --- | --- |
| `--explain` | Says how each estimate is counted, instead of the totals. |
| `--days DAYS` | How many days back to count, 7 by default. It takes a whole number above 0. |

`claude-shield savings` adds up `~/.claude-shield/savings.jsonl`, where every finished `run`, `go`, `resume` and `quick` writes one line. It shows what was spent, the estimated saving from fresh sessions, the estimated saving from cheaper models, and the total. The side without claude-shield is priced from `templates/prices.json`, the API prices with the date they were read. Interactive conversations are not estimated.

With rtk installed, it also prints rtk's own count of command output kept out of the context, from `rtk gain`. That count is not priced and stays out of the totals.

## shell-init

```bash
claude-shield shell-init [-h]
```

`claude-shield shell-init` prints a `claude` shell function. To use it, add this line to `~/.zshrc` or `~/.bashrc`:

```bash
eval "$(claude-shield shell-init)"
```

Then `claude "add a search page"` runs `claude-shield run "add a search page"`. The function only takes over a single argument that holds a space and does not start with `-`. `claude` alone, `claude -p "..."`, subcommands and every other form run Claude Code as before, and `claude --no-shield "..."` always does. The install never adds this function: you opt in. [design.md](design.md) says why claude-shield puts no wrapper on your PATH.

## cowork-plugin

```bash
claude-shield cowork-plugin [-h] [--out OUT]
```

| Option | What it does |
| --- | --- |
| `--out OUT` | The folder for the plugin folder and its zip. The default is `~/.claude-shield/cowork`. |

`claude-shield cowork-plugin` writes the `shield` plugin to `OUT/shield/` and zips it to `OUT/shield.zip`. It replaces an earlier `shield` plugin there, and it refuses a `shield` folder that holds anything else. It needs `zip` on your PATH; without it, the folder is ready and the command exits with 1.

Upload the zip in the Claude app: Customize, then Plugins, then Add, then Upload plugin. Build and upload it again after each `claude-shield update`. What the plugin brings to Cowork is in [cowork.md](cowork.md).

## Exit codes and stopping a run

| Code | Meaning |
| --- | --- |
| 0 | Done. |
| 1 | An error: a failed step, a missing plan, an unknown profile, no git repository, or a FAIL line in `doctor`. |
| 2 | The run needs you: a question in the handoff, a session that stopped without a handoff, or the session limit. Wrong arguments also exit with 2, except a misused `epic`, which exits with 1. |
| 3 | Stopped by you at the plan or archive question, or `done` refused because steps are open. |
| 130 | Ctrl-C. |

Ctrl-C stops the running claude session and everything it started, then exits. Nothing is deleted: the task memory stays in `.claude-shield/`, and `claude-shield resume` continues. A closed terminal or `kill` does the same and exits with 128 plus the signal number. Ctrl-Z pauses the session along with claude-shield, and `fg` resumes both.

## The internal hook command

`~/.claude/settings.json` runs `claude-shield hook` for Claude Code's hook events: SessionStart, UserPromptSubmit, PostToolUse, PostToolUseFailure and PreCompact, plus PreToolUse on Bash when the noise guard is on. Each entry is a command of this form, with the full path of the program:

```bash
test -x ~/.claude-shield/bin/claude-shield || exit 0; exec ~/.claude-shield/bin/claude-shield hook
```

The hook reads the event as JSON on its input and answers on its output. Headless sessions also get `claude-shield hook budget` on PreToolUse through `--settings`, which counts tool calls against the session budget. When claude-shield is not installed, a run passes the other hook entries the same way.

You never run `claude-shield hook` yourself, and it does not appear in `--help`. Any error inside it goes to `~/.claude-shield/logs/hook-errors.log`, and it exits 0 with no output, so it can never block a session.
