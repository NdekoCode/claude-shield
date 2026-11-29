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
- Per repository, the MCP tools its sessions never use, hidden once you agree, and the spellings of failing commands that work there.
- A savings estimate after each run, and `claude-shield savings` for the last 7 days.

[docs/how-it-works.md](docs/how-it-works.md) explains each part with its numbers.

## Requirements

- macOS or Linux. Windows is not supported: the program relies on Unix signals and process groups.
- [Claude Code](https://code.claude.com/docs/en/setup).
- To install with npm, pnpm or bun: Node.js 18 or newer. With Homebrew or a release archive, nothing more.
- To build from source: Rust 1.89 or newer, with cargo ([rustup.rs](https://rustup.rs)), and git.

The headless commands (`run`, `quick`, `go`, `resume`, `ship`, `epic --run`) use `claude -p`, so the `claude` command must be logged in in your terminal.

Four companion tools are optional. The install asks before it adds each one and prints the manual command when what it needs is missing. rtk, graphify and caveman come from a package manager, never a downloaded script. TokenEconomizer is cloned from GitHub at a commit claude-shield pins and added to Claude Code as a plugin, and only a typed yes adds it, never `--with-tools`.

| Tool | What it does | Needs |
| --- | --- | --- |
| rtk | compresses command output before it reaches Claude | cargo |
| graphify | builds a local code map so Claude reads fewer files | uv or pipx |
| caveman | gives shorter answers and tracks tokens | npm |
| [TokenEconomizer](https://github.com/microsoft/TokenEconomizer) | hides the tools a repository never uses and redirects a session that loops | git, Python 3.10 |

## Install

Pick one way. Each one gets the program onto your machine and ends with `claude-shield install`, which adds the hooks, skills and agents to Claude Code.

With npm, pnpm or bun, one command does both:

```bash
npx @ndekocode/claude-shield install
```

```bash
pnpm dlx @ndekocode/claude-shield install
```

```bash
bunx @ndekocode/claude-shield install
```

The package is `@ndekocode/claude-shield`. The unscoped `claude-shield` package on npm is another project.

With Homebrew, on macOS or Linux:

```bash
brew install ndekocode/tap/claude-shield
```

```bash
claude-shield install
```

Use the full name `ndekocode/tap/claude-shield`: Homebrew only loads formulae from a tap you trust, and installing by the full name trusts this one.

From a release archive: download the archive for your machine from the [latest release](https://github.com/NdekoCode/claude-shield/releases/latest), unpack it and run the program inside. The Linux programs are static, so they run on any distribution.

| Machine | Archive |
| --- | --- |
| Mac with Apple silicon | `claude-shield-aarch64-apple-darwin.tar.gz` |
| Mac with Intel | `claude-shield-x86_64-apple-darwin.tar.gz` |
| Linux on arm64 | `claude-shield-aarch64-unknown-linux-musl.tar.gz` |
| Linux on x86_64 | `claude-shield-x86_64-unknown-linux-musl.tar.gz` |

```bash
curl -fLO https://github.com/NdekoCode/claude-shield/releases/latest/download/claude-shield-aarch64-apple-darwin.tar.gz
```

```bash
tar -xzf claude-shield-aarch64-apple-darwin.tar.gz
```

```bash
./claude-shield-aarch64-apple-darwin/claude-shield install
```

The release also holds `checksums.txt`, with the SHA-256 of each archive. The macOS programs are not signed: if macOS refuses to open one you downloaded in a browser, remove the quarantine flag with `xattr -d com.apple.quarantine ./claude-shield-*/claude-shield`, then run the install again. A download with curl is not flagged.

From source, with Rust and git:

```bash
git clone https://github.com/NdekoCode/claude-shield.git
cd claude-shield
./install.sh
```

The script builds the program with cargo, which takes a minute or two the first time, then runs its `claude-shield install`.

A first install asks which profile to use: `pro20` for Claude Pro ($20) or `max100` for Claude Max ($100). With no terminal to ask on, it takes `pro20`.

Options, for `claude-shield install` and `./install.sh` alike:

- `--with-tools` adds every companion tool without asking, and `--no-tools` adds none. With neither, the install asks about each tool, or adds none when there is no terminal to ask on.
- `--profile max100` applies that profile and sets its model keys even where you already have values.

What the install writes:

- `~/.claude-shield/`: a copy of the program, `config.json`, `installed.json`, settings backups, session state, logs and the savings history. The hooks run that copy, so clearing the npm cache or removing the archive does not break them.
- `~/.local/bin/claude-shield`: a link to the program. When `~/.local/bin` is not on your PATH, the install prints the line that adds it for your shell. A Homebrew install makes no link, since Homebrew already puts `claude-shield` on your PATH.
- Three skills in `~/.claude/skills/` and two agents in `~/.claude/agents/`, all named `shield-*`.
- `~/.claude/settings.json`: the hook entries, plus the profile's model, advisor and effort, and `promptSuggestionEnabled` and `awaySummaryEnabled` set to false, only where you have no value yet. A backup is taken before every write.

claude-shield itself never writes `~/.claude/CLAUDE.md`. Two companion tools do, if you accept them: rtk adds `~/.claude/RTK.md` and an `@RTK.md` line, and graphify adds a line for its skill. Permission rules change in two cases only, both in a repository's `.claude/settings.local.json`: claude-shield's deny rules that hide unused MCP tools, once you agree (see [Tool pruning and command facts](#tool-pruning-and-command-facts)), and TokenEconomizer's own deny rules if you add it. Then open a new Claude session and check the install:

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
| A line that MCP tools never used here cost tokens on every request | `claude-shield prune apply` in a terminal, if you want them hidden |
| A line that claude-shield hides MCP tools | `claude-shield prune restore` in a terminal, when a task needs one of them |

After `/clear`, a handoff written in the last hour is read by the new session by itself.

The everyday commands:

- `claude-shield doctor` checks the install, the models, the tools and the hooks.
- `claude-shield run "<task>"` runs a big task in fresh sessions.
- `claude-shield resume` continues a run that stopped.
- `claude-shield done` archives the task memory once the work is merged.
- `claude-shield savings` shows what claude-shield saved in the last 7 days, as an estimate.
- `claude-shield profile [name]` lists the profiles or switches to one.
- `claude-shield prune` shows the MCP tools hidden or proposed in the current repository.

[docs/commands.md](docs/commands.md) lists every command and option.

### Tool pruning and command facts

Claude Code sends the definition of every MCP tool a session loads with each request. A server you never use in a repository still costs tokens on every message there. claude-shield reads the transcripts of each repository's sessions at session start, with no model call, and finds the MCP tools they load and never use.

A tool is proposed when no session claude-shield saw in the repository used it, and it sat unused over at least 10 prompts in 2 sessions, or over 5 sessions. Only MCP tools are candidates. Claude Code's built-in tools, the desktop app's own `mcp__ccd_*` tools and the patterns you list in `prune.protect` are never hidden. When every tool of a server qualifies, the rule names the whole server, such as `mcp__vercel`.

With the default `prune.mode`, `propose`, a session start tells Claude once what could be hidden and how many tokens it would save. Nothing changes until you type:

```bash
claude-shield prune apply
```

The rules go into `permissions.deny` of the repository's `.claude/settings.local.json` and apply from the next session on. While they are in force, every session start names them. To get tools back, run `claude-shield prune restore` for every tool claude-shield hid in the repository, or `claude-shield prune restore <rule>` for one. `claude-shield prune restore --all` does it in every repository, from any folder. A tool you give back is never proposed again in that repository.

With `prune.mode` set to `auto`, claude-shield writes the rules by itself once every other session of the repository has been idle for an hour, or once the proposal has waited 24 hours. The hour matters: the tool list is part of every request, so a conversation resumed after the change re-reads its whole history at full price. `off` stops the proposals and the writes.

Command facts come from the same reading. When a command fails because its program or a module is missing, then another spelling of it works in the same session, and 3 sessions of the repository show the same repair, later sessions there start with a line such as:

```text
`pytest …` fails here with command not found; `uv run pytest …` works.
```

A session gets 4 facts and 600 characters at most. A fact retires once its failing spelling works as typed in 2 sessions. Only commands of one segment count, and never one with `VAR=value` in front, since the value may be a secret. `claude-shield facts` lists the facts, `claude-shield facts forget <number>` drops one for good, and `facts.enabled` set to false turns them off.

Both step aside while TokenEconomizer is on in Claude Code: claude-shield then counts, proposes and writes nothing, and adds no facts. The rules it wrote earlier go back at the first session start where the repository's other sessions are idle, or 24 hours later at the latest, and that session start says so. Until then, sessions still hear which tools are hidden. `claude-shield prune restore` keeps working.

Tool pruning reads two kinds of transcript lines that Claude Code writes but does not document: `api-request-shape`, the tools sent with each request, and `deferred_tools_delta`, the tools Claude Code holds back until a session searches for them. Claude Code 2.1.295 and later write them, and `claude-shield doctor` warns when the newest session of a repository has none.

The ideas and the thresholds come from [microsoft/TokenEconomizer](https://github.com/microsoft/TokenEconomizer), under the MIT license. No code was copied. [docs/how-it-works.md](docs/how-it-works.md#tool-pruning-and-command-facts) has the details.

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

On a terminal you see each session at work: what Claude says, the tools it ran, its agents, its time and its tokens. A question Claude asks shows with its choices, and your answer goes back to the same session. You can also type a message on the `❯` line under the live view, with or without `--yes`: Enter sends it to the session, which reads it after its running tools. A line sent while no session listens, such as during the final review, shows as Not sent, and nothing you type during a run reaches your shell afterwards.

A run never commits, pushes or starts `/ship`. Type `/code-review` and `/ship` in Claude yourself when the branch is ready. A small task such as `claude-shield run "rename getUser to fetchUser"` skips the plan and runs on the quick model.

After the cost, the run prints what claude-shield saved, as an estimate. Sample output:

```text
Saved about $6.70 of $9.80 (68%) on this run (estimate).
- Fresh sessions: about 1.4M fewer tokens re-read, $2.10.
- Cheaper models: $4.60, steps on haiku and sonnet instead of opus.
How it is counted: claude-shield savings --explain
```

The fresh-sessions line compares the run with one conversation doing the whole task. If you would have typed `/clear` between steps yourself, you saved less: read it as the most it could be.

### Profiles

| Profile | Main model | Advisor | Plan | Build | Review | Quick |
| --- | --- | --- | --- | --- | --- | --- |
| `pro20` (default) | sonnet, effort medium | opus | opus | sonnet | opus | haiku |
| `max100` | opusplan, effort high | fable | opus | sonnet | opus | haiku |

`pro20` is made for Claude Pro ($20) and `max100` for Claude Max ($100). With `max100`, Fable is only the advisor of your own conversations: runs never call it.

The install sets the main model, the advisor and the effort only where you have no value. On a terminal it asks before it turns the advisor on, since each advisor call sends the whole conversation and is billed apart; a no stays recorded. With no terminal to ask on, or with a profile chosen by name, it turns the advisor on and says so, with `/advisor off` to turn it off. A value you remove after the install stays removed when you update. `claude-shield profile <name>` sets them for real, and the uninstall puts your previous values back.

### Update

Update the same way you installed. `claude-shield update` prints the command for your install when it cannot do the update itself.

- npm, pnpm or bun: run the install again with `@latest`, such as `npx @ndekocode/claude-shield@latest install`.
- Homebrew: `brew upgrade claude-shield`, then `claude-shield install`. Until you run the install, `claude-shield doctor` warns that the hooks still use the older copy.
- Release archive: download the new archive and run its `claude-shield install`.
- From source:

```bash
claude-shield update
```

It runs `git pull` in the checkout you installed from, builds it with cargo and installs the result. If the build fails, your installed claude-shield does not change. `--tools` also upgrades graphify and caveman, and moves a TokenEconomizer that claude-shield installed to the commit it pins. It never updates rtk and only says where rtk stands.

### Uninstall

```bash
claude-shield uninstall
```

It removes the hooks, skills, agents and program, and puts your settings back, key by key, unless you changed a key yourself since the install. The tools claude-shield hid stay hidden: run `claude-shield prune restore --all` first to give them back. Add `--purge` to also delete `~/.claude-shield`, savings history included, except TokenEconomizer's clone while Claude Code still reads the plugin from it. Project folders named `.claude-shield/` stay, since they hold your plans and decisions. The companion tools stay too, and the uninstall prints how to remove each one. From a checkout, `./uninstall.sh` does the same.

After a Homebrew install, also remove the formula:

```bash
brew uninstall claude-shield
```

## Trade-offs

Some parts of claude-shield cost tokens, time or control. These are the ones to know before you install, with the setting that changes each one when there is one.

### In your Claude Code setup

- It applies to every project. The hooks go into `~/.claude/settings.json`, so every session on the machine gets the rules and the guards, and every git repository you open gets a `.claude-shield/` folder that git ignores. `project.auto_init` set to false stops the folder and the code map, but nothing turns the hooks off for one project.
- Every session starts with about 340 words of rules. The project's test, build and lint commands come with them, and every message re-reads both, which matters most across many short sessions.
- The advisor rule spends tokens. Each advisor call sends the whole conversation to another model: Opus with `pro20`, or Fable with `max100`, which Claude Code's docs say can bill usage credits instead of your plan's limits.
- The hooks run on every message and every tool call. Each event starts the program, and a hook that fails stays silent: `claude-shield doctor` warns when `~/.claude-shield/logs/hook-errors.log` is not empty.
- Without rtk, noisy commands are refused. A test, build or lint command with no pipe or quiet flag is denied, and the quieter one suggested keeps only the last 40 lines. `guards.noise_guard` set to `off` turns this off.
- Tool pruning edits a repository's settings. `claude-shield prune apply`, or auto mode, adds deny rules to the repository's `.claude/settings.local.json`, and the desktop app copies that file into the worktrees it creates. A hidden tool stays hidden in every session there until `claude-shield prune restore`. claude-shield only removes the names it added. `prune.mode` set to `off` stops it.
- A changed deny list costs one full re-read. A conversation resumed after the rules change re-reads its whole history at full price, since the tool list is part of every request. After `prune apply`, start new sessions rather than resuming old ones.
- Session starts do more in a repository. Each one reads up to 10 earlier sessions that have been idle for an hour, for about 2 seconds at most, and may add 600 characters of command facts.
- Two Claude Code features go off. Where you have no value, the install sets `promptSuggestionEnabled` and `awaySummaryEnabled` to false; set either to true in your own `settings.json` to keep it.
- TokenEconomizer acts on its own once you add it. Its tool pruning writes deny rules into each repository's `.claude/settings.local.json`, and its loop judge asks Haiku, a billed model call, when a session seems to loop. Its authors report 18.4 to 30.9% lower mean cost on SWE-Bench tasks; claude-shield has not measured it. `claude-shield uninstall` prints how to remove it.
- It builds from source. The install needs Rust 1.89 and a first build of a minute or two, and `claude-shield update` rebuilds the checkout you installed from, so keep that folder.

### In a headless run

- Sessions act without asking you. They run in Claude Code's `auto` permission mode, so you approve the plan, not each edit or command. `run.permission_mode` set to `acceptEdits` is stricter, with `run.allowed_checks` set to true so the tests still run.
- Your uncommitted changes join the run's. The final review reads `git diff HEAD`, so commit your own work before you start.
- Reviews and repairs are extra sessions. A run adds a plan review and a final review on Opus, which the savings estimate counts as spent, and up to 2 repair sessions when tests stay red. `run.plan_review` and `run.final_review` set to false skip the reviews, and `claude-shield quick` runs one session with neither.
- Tests run after every build session. They run for up to 10 minutes each time, in each changed repository; for a slow suite or one that needs a database, set `run.tests_between_sessions` to false.
- A step marked too low runs on a small model. A `[simple]` step runs on Haiku, and the level only goes up in the repair sessions, once tests stay red. Read the marks before you type `go`, and ask for a change such as "step 3 is hard".
- A run waits for you. The archive question, the plan approval and each question Claude asks during a session wait for your answer in the terminal, so nothing goes on while you are away. With `--yes` or with no terminal, the run answers the first two itself, and a session lists its questions under `## Needs you` in the handoff instead.
- Sessions cannot answer prompts. Headless sessions have no terminal, so a password or yes/no prompt fails at once; do those steps yourself before the run.
- TokenEconomizer is off in a run. Each session a run starts gets `TE_DISABLE=1`, so its pruning and its loop judge leave run sessions alone.
- Usage limits are not tracked. A failed plan or build session stops the run, whatever the cause, and `claude-shield resume` continues it later.

## Limits

- Savings are estimates. They compare the run with one that never happened: the whole task in one conversation, every step on your own model. They are priced at the API rates in `templates/prices.json`, read on 2026-11-27. Interactive conversations are not estimated.
- The compaction point is partly measured. Claude Code's docs give about 967K for a 1M window, 33K below it, and no number for a window you set yourself, such as 400K. claude-shield uses the same 33,000-token reserve for every window, measured on 2026-11-27 over automatic compactions made by Claude Code 2.1.270 to 2.1.332. A later Claude Code may move it.
- The hooks only warn. Interactive Claude Code cannot clear its own context, so in a normal session claude-shield can only tell you to type `/compact` or `/clear`. Only headless runs start fresh sessions by themselves.
- The rules are instructions. The model can still ignore them, and the same goes for the loop and context messages. Only the noisy-command guard and the tool-call budget of headless sessions refuse a call.
- Tool pruning starts from zero. Only sessions that start after the install count, so a repository needs 2 to 5 sessions before a first proposal. A tool it hid stays hidden for a task that needs it next week, until you give it back.
- Command facts see little. In a chain or a pipe, Claude Code's transcript does not say which part failed, so only commands of one segment count, and only errors that say the program or a module is missing or cannot run.
- Cowork gets less. The Cowork plugin brings the rules, skills and agents, and none of the guards. See [docs/cowork.md](docs/cowork.md).
- Unix only. macOS and Linux. On the Linux text console (`TERM=linux`), a run draws its progress with plain ASCII marks.

## Documentation

- [docs/how-it-works.md](docs/how-it-works.md): the rules, the project setup, each guard, tool pruning and command facts, headless runs, task memory, epics and the savings estimate.
- [docs/commands.md](docs/commands.md): every command and option.
- [docs/configuration.md](docs/configuration.md): every setting in `config.json`.
- [docs/cowork.md](docs/cowork.md): the plugin for Cowork.
- [docs/design.md](docs/design.md): the design choices and their reasons.
- [CONTRIBUTING.md](CONTRIBUTING.md): how to build, test and contribute.
- [SECURITY.md](SECURITY.md): reporting a vulnerability.

## License

MIT, see [LICENSE](LICENSE).

claude-shield is an independent project, not affiliated with Anthropic.
