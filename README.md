# claude-shield

claude-shield is a companion for Claude Code that cuts token use on Pro and Max plans while you keep using `claude` as before. It adds rules, guards, skills and agents to your Claude Code setup, and a command that runs big tasks in short, fresh sessions.

## Why your plan's tokens run out

- Every message re-reads the whole conversation. A long session pays for its whole history on every turn. claude-shield reads the real context size from the session's transcript and has Claude tell you when to type `/compact` or `/clear`.
- A cold cache costs full price. After an hour away, the prompt cache has expired, so your next message re-reads everything at full price. claude-shield warns you when you come back to a large conversation.
- Noisy commands fill the context. One test or build run can print thousands of lines that every later message carries. Without rtk, claude-shield refuses the noisy form and suggests one that keeps the last 40 lines and the exit code.
- Loops repeat the same failing fix. After the same error 3 times, or 5 failures in a row, claude-shield makes Claude stop, explain the problem and offer three different ideas.
- A strong model does small steps. In a headless run, claude-shield puts each step of the plan on a model that fits it: with the shipped profiles, Haiku for simple steps, Sonnet for normal ones and Opus for hard ones.

## What you get

- Nine short rules at the start of every session: answer first, plan before non-trivial code, keep tool output small, log reversible choices instead of asking.
- Four guards in your normal sessions: loops, context size, cold cache and noisy commands.
- Project setup without questions: the stack's quiet test commands, a `.claude-shield/` folder that git ignores, and a code map when graphify is installed.
- `claude-shield run "<task>"`: a plan you approve, then a build in fresh sessions, each step on the model of its level, then a final review.
- Task memory in `.claude-shield/`: the plan, the decisions log and the handoffs between sessions.
- A savings estimate after each run, and `claude-shield savings` for the last 7 days.

[docs/how-it-works.md](docs/how-it-works.md) explains each part with its numbers.

## Requirements

- macOS or Linux. Windows is not supported: the program relies on Unix signals and process groups.
- [Claude Code](https://code.claude.com/docs/en/setup).
- Rust 1.89 or newer, with cargo, to build the program: [rustup.rs](https://rustup.rs).
- git.

The headless commands (`run`, `quick`, `go`, `resume`, `ship`, `epic --run`) use `claude -p`, so the `claude` command must be logged in in your terminal.

Three companion tools are optional. The install asks before it adds each one, uses a package manager only, never a downloaded script, and prints the manual command when the package manager is missing.

| Tool | What it does | Needs |
| --- | --- | --- |
| rtk | compresses command output before it reaches Claude | cargo |
| graphify | builds a local code map so Claude reads fewer files | uv or pipx |
| caveman | gives shorter answers and tracks tokens | npm |

## Install

```bash
git clone https://github.com/NdekoCode/claude-shield.git
cd claude-shield
./install.sh
```

The script builds the program with cargo, which takes a minute or two the first time, then the program installs itself. A first install asks which profile to use: `pro20` for Claude Pro ($20) or `max100` for Claude Max ($100). With no terminal to ask on, it takes `pro20`.

Options:

- `./install.sh --with-tools` adds every companion tool without asking, and `./install.sh --no-tools` adds none. With neither, the install asks about each tool, or adds none when there is no terminal to ask on.
- `./install.sh --profile max100` applies that profile and sets its model keys even where you already have values.

What the install writes:

- `~/.claude-shield/`: the program, `config.json`, `installed.json`, settings backups, session state, logs and the savings history.
- `~/.local/bin/claude-shield`: a link to the program. When `~/.local/bin` is not on your PATH, the install prints the line that adds it for your shell.
- Three skills in `~/.claude/skills/` and two agents in `~/.claude/agents/`, all named `shield-*`.
- `~/.claude/settings.json`: the hook entries, plus the profile's model, advisor and effort, and `promptSuggestionEnabled` and `awaySummaryEnabled` set to false, only where you have no value yet. A backup is taken before every write.

claude-shield itself never writes `~/.claude/CLAUDE.md` and never changes permissions. Two companion tools do, if you accept them: rtk adds `~/.claude/RTK.md` and an `@RTK.md` line, and graphify adds a line for its skill. Then open a new Claude session and check the install:

```bash
claude-shield doctor
```

## Use

### First session

Open Claude Code in a git repository as usual. The first session sets the project up without asking: it detects the stack and its test commands, creates `.claude-shield/`, and starts the code map in the background when graphify is installed.

### Everyday use

You work as before. These are the messages claude-shield may add, and what to type:

| You see | What to type |
| --- | --- |
| Claude says the context is large | `/compact` to go on with the same task, or `/clear` to start another one |
| A warning that your message re-read a cold cache at full price | `/clear` first for another task, or `/compact` first for the same one |
| Claude stops after a loop and offers three ideas | the number of an idea, or a direction of your own |
| A noisy command denied, with a quieter one suggested | nothing: Claude can run the suggestion |

After `/clear`, a handoff written in the last hour is read by the new session by itself.

The everyday commands:

- `claude-shield doctor` checks the install, the models, the tools and the hooks.
- `claude-shield run "<task>"` runs a big task in fresh sessions.
- `claude-shield resume` continues a run that stopped.
- `claude-shield done` archives the task memory once the work is merged.
- `claude-shield savings` shows what claude-shield saved in the last 7 days, as an estimate.
- `claude-shield profile [name]` lists the profiles or switches to one.

[docs/commands.md](docs/commands.md) lists every command and option.

### Big tasks

Interactive Claude Code cannot clear its own context, so a long task is cheaper headless:

```bash
claude-shield run "add password reset with email and tests"
```

1. The plan model writes `.claude-shield/PLAN.md`, with checkbox steps sized for one short session each, and marks each step simple, normal or hard.
2. The review model checks the plan.
3. You read it and type `go`, write your changes, or type `q`.
4. The build runs in fresh sessions, each step on the model of its level. A session ends after about 60k new tokens or 30 tool calls: it writes a handoff, and the next session continues from it.
5. When the build says it is done but tests are red, up to 2 repair sessions fix the cause.
6. The review model reads the changes, and you see the decisions and what every session cost.

A run never commits, pushes or starts `/ship`. Type `/code-review` and `/ship` in Claude yourself when the branch is ready. A small task such as `claude-shield run "rename getUser to fetchUser"` skips the plan and runs on the quick model.

After the cost, the run prints what claude-shield saved, as an estimate. Sample output:

```text
Saved about $6.70 of $9.80 (68%) on this run (estimate).
- Fresh sessions: about 1.4M fewer tokens re-read, $2.10.
- Cheaper models: $4.60, steps on haiku and sonnet instead of opus.
How it is counted: claude-shield savings --explain
```

### Profiles

| Profile | Main model | Advisor | Plan | Build | Review | Quick |
| --- | --- | --- | --- | --- | --- | --- |
| `pro20` (default) | sonnet, effort medium | opus | opus | sonnet | opus | haiku |
| `max100` | opusplan, effort high | fable | opus | sonnet | opus | haiku |

`pro20` is made for Claude Pro ($20) and `max100` for Claude Max ($100). With `max100`, Fable is only the advisor of your own conversations: runs never call it.

The install sets the main model, the advisor and the effort only where you have no value. `claude-shield profile <name>` sets them for real, and the uninstall puts your previous values back.

### Update

```bash
claude-shield update
```

It runs `git pull` in the checkout you installed from, builds it with cargo and installs the result. If the build fails, your installed claude-shield does not change. `--tools` also upgrades graphify and caveman. It never updates rtk and only says where rtk stands.

### Uninstall

From the checkout:

```bash
./uninstall.sh
```

It puts your settings back, key by key, unless you changed a key yourself since the install. Add `--purge` to also delete `~/.claude-shield`, savings history included. Project folders named `.claude-shield/` stay, since they hold your plans and decisions. The companion tools stay too, and the uninstall prints how to remove each one.

## Limits

- Savings are estimates. They are priced at the API rates in `templates/prices.json`, read on 2026-11-27. Interactive conversations are not estimated.
- The compaction point is partly measured. Claude Code's docs give about 967K for a 1M window, 33K below it, and no number for a window you set yourself, such as 400K. claude-shield uses the same 33,000-token reserve for every window, measured on 2026-11-27 over automatic compactions made by Claude Code 2.1.270 to 2.1.332. A later Claude Code may move it.
- The hooks only warn. Interactive Claude Code cannot clear its own context, so in a normal session claude-shield can only tell you to type `/compact` or `/clear`. Only headless runs start fresh sessions by themselves.
- The rules are instructions. The model can still ignore them, and the same goes for the loop and context messages. Only the noisy-command guard and the tool-call budget of headless sessions refuse a call.
- Cowork gets less. The Cowork plugin brings the rules, skills and agents, and none of the guards. See [docs/cowork.md](docs/cowork.md).
- Unix only. macOS and Linux.

## Documentation

- [docs/how-it-works.md](docs/how-it-works.md): the rules, the project setup, each guard, headless runs, task memory, epics and the savings estimate.
- [docs/commands.md](docs/commands.md): every command and option.
- [docs/configuration.md](docs/configuration.md): every setting in `config.json`.
- [docs/cowork.md](docs/cowork.md): the plugin for Cowork.
- [docs/design.md](docs/design.md): the design choices and their reasons.
- [CONTRIBUTING.md](CONTRIBUTING.md): how to build, test and contribute.
- [SECURITY.md](SECURITY.md): reporting a vulnerability.

## License

MIT, see [LICENSE](LICENSE).

claude-shield is an independent project, not affiliated with Anthropic.
