# How claude-shield works

This page explains what claude-shield does inside a Claude Code session and during a headless run, with the numbers it uses. The numbers are the defaults of `~/.claude-shield/config.json`: [configuration.md](configuration.md) lists every key, and [commands.md](commands.md) lists every command.

## Session rules

At the start of every session, the SessionStart hook sends Claude nine short rules. Your own CLAUDE.md files and the project's instructions win when they disagree. claude-shield itself never writes `~/.claude/CLAUDE.md`; rtk and graphify add a line there when you install them.

1. Answers: the result goes on the first line, followed by the risks and what Claude needs from you. Warnings come before the step they cover, and the decision you need comes last. Claude may think as long as the task needs: the rule only limits what it writes to you.
2. Autonomy: when the answer is in the code, Claude looks there instead of asking. For a choice that can be undone, it takes the simpler option and adds one line to `.claude-shield/DECISIONS.md`. It asks you only about what cannot be undone: deleting data, pushing, paying, writing to anyone.
3. Plans: before code on a non-trivial change, Claude uses the `shield-plan` skill and waits for your "go". When a plan breaks halfway, it stops and says what broke.
4. Cheap helpers: to explore more than 3 files, Claude uses the `shield-scout` agent, which runs on Haiku at low effort and returns path:line facts. Mechanical steps of an approved plan go to the `shield-builder` agent, which runs on Sonnet at medium effort.
5. Small output: quiet flags, `2>&1 | tail -n 40`, `rg -l` and file ranges keep tool output short. A check that repeats becomes a script in `.claude-shield/scripts/`. Throwaway files go in `.claude-shield/tmp/`, never in the repository tree.
6. Advisor: Claude consults the advisor before it commits to an approach, when it is stuck, and before it declares a task done.
7. Review and ship: before a commit, Claude suggests `/code-review`. When the branch is ready, it tells you to type `/ship` and never starts `/ship` or `/steward` itself. For a side question, it suggests `/btw`.
8. Large context: when claude-shield reports a large context, Claude tells you at the next clean break to type `/compact` or `/clear`.
9. Loops: when claude-shield reports a loop, Claude stops and follows the `shield-unstuck` skill.

Sessions of a headless run get the same rules without the advisor rule. On a terminal they also get a note that you answer their questions live. Elsewhere, and with `--yes`, the note says nobody reads their questions until the run ends, so they decide reversible choices themselves and list anything that cannot be undone under `## Needs you` in `.claude-shield/HANDOFF.md`.

The install also adds three skills and two agents:

- `shield-plan` reads the files a change touches and says how they work now. It writes `.claude-shield/PLAN.md` with two options, a recommendation, the risks and numbered checkbox steps, writes the failing tests first, then waits for "go".
- `shield-handoff` writes `.claude-shield/HANDOFF.md` for a session that remembers nothing: the goal, what is done and how it was checked, the decisions, what did not work, the files touched and the exact next step. Every fact is tagged `(verified: <command or file:line>)` or `(unchecked)`, and the file stays under 60 lines.
- `shield-unstuck` stops a loop: no more code, the problem in two lines, what was tried and why it failed, and three different ideas for you to pick from.
- `shield-scout` and `shield-builder` are the two agents of rule 4.

## Project setup

In a git repository, every session start sets the project up without asking. Your home folder and the filesystem root are never set up, and `project.auto_init` set to false turns this off.

- Stack: claude-shield detects Node, Python, Rust, Go, .NET, Java, Ruby, PHP, Dart and Flutter, Swift, and a Makefile with a test target. It writes the quiet test, build and lint commands it found into the session, such as `cargo test -q 2>&1 | tail -n 40` for Rust. When the root has no known manifest, it looks one level down, in up to 20 folders, so a monorepo with `api/` and `web/` is found.
- Task memory: it creates `.claude-shield/` at the root of the repository. The folder holds its own `.gitignore` that ignores everything in it, so `git status` stays clean and no tracked file changes.
- Code map: when graphify is installed, it builds a map of the code in the background with `graphify update --no-cluster`, at low priority, and adds `graphify-out/` to `.git/info/exclude`. A map older than 12 hours (`project.graphify_refresh_hours`) is rebuilt. Sessions are then told to run `graphify query "<question>" --budget 1500` before they read many files. `project.graphify` set to `off` stops the map.

A folder that is outside any git repository and holds repositories one or two levels down becomes a **workspace**. claude-shield checks at most 20 repositories there. `.claude-shield/` lives at the workspace root only, nothing is written into the repositories, and each repository gets its own code map the first time a session touches one of its files.

## The guards

The hooks watch four things during a session. A hook that fails logs its error to `~/.claude-shield/logs/hook-errors.log` and prints nothing, so a bug in claude-shield never blocks your session.

### Loops

When a tool call fails, the hook records two things. The first is what failed: for a shell command, the program and its first two arguments that are not flags, so `npm test` and `npm test -- --watch=false` count as one command; for an edit, the file. The second is a fingerprint of the error: the last 20 lines, with durations, clock times, hex values and temporary paths removed.

When the same command fails 3 times with the same fingerprint (`guards.max_same_failures`), or 5 tool calls fail in a row (`guards.max_failures_in_a_row`), the hook stops Claude. Claude then writes no more code, explains the problem in two lines, lists what it tried and why each try failed, and offers three different ideas. You pick one.

A changed error resets the count, because the work moved on: a red test going from 5 failures to 2 never trips the breaker. A successful call resets the streak. Your own denials and interruptions never count.

In a headless run, Claude writes the same content under `## Blocked` in the handoff and ends its turn. The run then shows it to you and asks for your answer.

### Context size

Every message re-reads the whole conversation, so a large context costs on every turn. On each message and after each tool call, the hook reads the real token count of the latest request from the session transcript.

The first warning comes when the session has added 90,000 tokens since it started (`guards.handoff_growth_tokens`), or when the context reaches 80% of the point where Claude Code compacts (`guards.handoff_window_ratio`). The second comes at twice that growth, 180,000 tokens, or at 95% of the point. The warning goes to Claude. At the first level, Claude tells you at the next clean break, never in the middle of an edit. At the second level, it starts no new step and tells you at once. Either way, the choice is yours:

- `/compact` to go on with the same task;
- `/clear` to start another one.

A resumed or forked conversation keeps its old context, so it can warn on its first message. The warning usually comes first, but one large tool result can jump past the compaction point.

claude-shield puts the compaction point 33,000 tokens below the session's window. Claude Code's docs give that distance for a 1M window only, at about 967k. For a window set with `autoCompactWindow` or `CLAUDE_CODE_AUTO_COMPACT_WINDOW` they give no number, so the reserve was measured on 2026-11-27 over the 300 automatic compactions in one machine's transcripts, made by Claude Code 2.1.270 to 2.1.332. Sessions with a 400k window compacted between 365k and 370k (146 of 200, on Claude Code 2.1.325 to 2.1.331). Sessions with the 1M context and no window set compacted between 950k and 975k, and a 100k window between 55k and 75k. A later Claude Code may move the point.

claude-shield looks for the window in this order, and the first match wins:

1. `guards.context_window_tokens` in claude-shield's config, when it is above 0;
2. the `CLAUDE_CODE_AUTO_COMPACT_WINDOW` variable, where under 100k counts as 100k and over 1M as 1M;
3. `autoCompactWindow` in the project's `.claude/settings.local.json`, then its `.claude/settings.json`, then `~/.claude/settings.json`, with a value for the model under `modelSettings` before the top-level one.

A window read from 2 or 3 is capped at the model's context. With no window set, claude-shield expects a model with a 200k context to compact at about 167k, its 33k reserve below the window. A model with the 1M context and no window set has no fixed point here, since Claude Code's docs only say about 967k: there, only the growth warning applies, long before. With `CLAUDE_CODE_DISABLE_1M_CONTEXT=1`, every model counts as 200k. claude-shield does not read `CLAUDE_CODE_AUTOCOMPACT_PCT_OVERRIDE`.

Before each compaction, automatic or from `/compact`, the PreCompact hook asks Claude Code for a summary written like a handoff: the goal, what is done and how it was checked, the decisions, what did not work, the files touched and the exact next step, with anything unchecked marked as such.

After `/clear`, a `.claude-shield/HANDOFF.md` written in the last hour is read by the new session by itself. An older one is only mentioned, so a `/clear` for a new topic is not taken over by a stale handoff.

### Cold cache

The prompt cache expires after a pause. When you send a message after 60 minutes or more without a reply (`guards.cold_cache_minutes`) to a conversation of 60,000 tokens or more (`guards.cold_cache_min_tokens`), you see a warning that this message re-reads the whole conversation at full price. It gives the same choice: `/clear` first for another task, `/compact` first to go on with this one. The warning shows once per pause.

### Noisy commands

Test, build and lint commands can print thousands of lines into the conversation. The PreToolUse hook on Bash watches these:

- `npm`, `pnpm`, `yarn` and `bun` with `test`, `build` or `lint`;
- `npx` with `jest`, `vitest`, `tsc`, `eslint` or `next build`, and `jest` or `vitest` alone;
- `cargo test`, `cargo build` and `cargo clippy`;
- `pytest`, also through `python -m`, `uv run` or `poetry run`;
- `go test`, `go build`, `dotnet test`, `dotnet build`, `mvn`, `gradle` and `./gradlew`;
- `docker build` and `docker compose build`;
- `git log` without a limit.

A command passes as it is when it already pipes or redirects its output, uses a quiet flag such as `-q`, `--quiet` or `--silent`, runs in the background, or starts with `rtk`. Otherwise the hook denies it and suggests a quieter one: `set -o pipefail; <command> 2>&1 | tail -n 40`, which keeps the command's exit code. `cargo clippy` and `cargo build` also get `--message-format=short`, and `npx tsc` gets `--pretty false`, so the 40 lines hold 40 problems. For `git log`, the suggestion is `git log --oneline -n 20`. The guard never rewrites a command behind your back: Claude sees the denial and can run the suggestion instead.

With rtk, this guard is off by default: `guards.noise_guard` set to `auto` turns it on only when rtk's hook is missing from `~/.claude/settings.json`, checked when you install or update. `on` and `off` force it either way.

## Tool pruning and command facts

Claude Code sends the definition of every MCP tool a session loads with each request. claude-shield finds the MCP tools a repository's sessions load and never use, and hides them once you agree. From the same reading it learns which spelling of a failing command works in the repository. Both run in the SessionStart hook, with no model call and no other hook.

### Reading sessions

A repository is the unit. claude-shield finds the main checkout from any worktree by reading git's own files, and every checkout shares one state: `.claude-shield/prune.json` in the main checkout. Outside a git repository, and in a repository at your home folder, neither mechanism runs.

Each session start registers its session there. Then it reads the other registered sessions whose transcript has not changed for an hour, each from where its last reading stopped, so a resumed session is read on later. One session start reads 10 sessions at most and stops after about 2 seconds; the rest waits for the next one. A lock file, `prune.lock`, keeps two session starts from updating the state at once: when it is taken, the second one skips the reading instead of waiting. A registered session whose transcript does not exist yet stays registered, and every session leaves the list 30 days after it registered.

From each transcript, claude-shield takes:

- the tools the session loaded: every tool its `api-request-shape` lines list, plus the deferred tools its `deferred_tools_delta` lines add and remove;
- the tools it used, its subagents' calls included;
- the prompts you typed, without slash commands, `!` commands, their output, compaction summaries, interruptions and notifications;
- its one-segment Bash calls, with their exit code and error text, for the facts.

`api-request-shape` and `deferred_tools_delta` are lines Claude Code writes since 2.1.295 and does not document. A session without them still gives its deferred and used tools. `claude-shield doctor` warns when the newest session of the current folder has no tool list.

Nothing is imported: a repository starts from zero with its first session after the install. Sessions of a headless run are never registered.

### The evidence rule

Only MCP tools are candidates. Claude Code's built-in tools are never hidden: a prompt or a skill can ask for one any day, and their list changes with each Claude Code release. The desktop app's `mcp__ccd_*` tools stay too, since its task list and turn wrap-up run through them, and so does every tool that matches a pattern of `prune.protect`.

A candidate is proposed when no session claude-shield saw in the repository used it, and it sat unused over at least 10 prompts across at least 2 sessions, or over 5 sessions. A tool listed anywhere in a session counts as unused over all of that session's prompts. When every tool of a server qualifies, the rule names the server, such as `mcp__vercel`, so a tool the server adds later is hidden too. Otherwise each tool gets its own rule. The tokens a rule saves are the bytes of its tools' definitions divided by 4.

A rule that a deny list already covers, yours or claude-shield's, and a rule you gave back are never proposed.

### Proposing and writing

With `prune.mode` set to `propose`, the default, a session start adds one line when the proposal holds a rule no earlier line named. It lists the 8 rules that cost the most, each with its tokens, says how many more `claude-shield prune` shows, and tells Claude to pass on, once, that you can type `claude-shield prune apply` in a terminal. Claude cannot run it: its shell may not write the settings file, and hiding tools needs your yes.

With `prune.mode` set to `auto`, the session start writes the rules by itself when the repository is quiet: every other registered session's transcript unchanged for an hour and fully read. A proposal that has waited 24 hours is written even while the repository is busy. The wait is there because the tool list is part of every request: a conversation resumed after the change sends its whole history to the prompt cache again, at full price. `off` stops the proposals and the writes, and the reading goes on while the facts are on.

While rules are in force, every session start adds a line that names the hidden tools, 8 at most and then "and N more", with `claude-shield prune restore` to get them back.

### Where the rules go

Rules are bare names in `permissions.deny` of the main checkout's `.claude/settings.local.json`, and of the current checkout's file when the session or the command runs in another worktree. The Claude desktop app copies the main checkout's file into each worktree it creates, so a new desktop worktree starts with the rules. A worktree made with `git worktree add` gets no copy: it holds the rules once `prune apply` or auto mode runs there.

A rule written during a session start applies from the next session on: the session that starts has already loaded its settings.

claude-shield records each name it adds, per file, before it writes the file, and only ever removes those. A name already in the list is not recorded, and the entries you wrote are never touched. It refuses, with one line and no change, a file that is not a JSON object, a file git tracks, and a symlink. When it creates the file, it adds `/.claude/settings.local.json` to `.git/info/exclude` unless git already ignores it, so `git status` stays clean. Every write goes to a temporary file first, which then replaces the old one.

`claude-shield prune restore` removes the recorded names from the file of every checkout that `git worktree list` names, desktop copies included, and marks them kept: never proposed again in that repository. `claude-shield prune restore --all` does it in every repository listed in `~/.claude-shield/prune-repos.json`, the list of repositories where claude-shield wrote rules.

### Command facts

A fact comes from one session: a Bash command fails with an environment error, then a later command runs the same program spelled another way and succeeds.

- Only a command of one segment counts, optionally after `cd DIR &&`. In a chain or a pipe, the transcript marks only the last exit code, so the part that failed is unknown. The quieter form the noise guard suggests, `set -o pipefail; <command> 2>&1 | tail -n 40`, counts as the command itself.
- The program is the word after `cd DIR &&` and the launchers `npx`, `uv run`, `poetry run`, `pipenv run`, `bundle exec`, `pnpm exec` and `python -m`. `python3` and `python3.12` count as `python`. The spelling is the command up to and including the program, shown with `…` for its arguments.
- Only environment errors count: exit code 127 or "command not found" ("is not recognized as" on Windows), "No module named" or `ModuleNotFoundError`, "Cannot find module", and exit code 126 or "permission denied" on the program. A test failure, a compile error, a hook refusal or an error printed by rtk never counts.
- A command with `VAR=value` in front of the program never counts, since the value may be a secret the fact would leave out. Nor does a spelling over 80 characters or one that holds quotes, `$` or a backtick.

A fact becomes active once 3 sessions show the same repair, and retires once its failing spelling works as typed in 2 sessions after its last confirmation. A session gets the first active facts that fit in 4 facts and 600 characters, header included, right after the project lines:

```text
Command facts (learned by claude-shield from earlier sessions here):
- `pytest …` fails here with command not found; `uv run pytest …` works.
```

The facts live in `.claude-shield/facts.json` of the main checkout. `claude-shield facts` lists them, and `claude-shield facts forget <number>` drops one for good.

### When TokenEconomizer is on

TokenEconomizer is a Claude Code plugin that prunes tools by itself. While it is turned on in `~/.claude/settings.json`, a session start registers, reads, learns, proposes and writes nothing for either mechanism, and adds no facts and no proposal. `claude-shield prune`, `prune apply`, `facts` and `facts forget` print one line instead. The rules claude-shield wrote earlier go back, so one repository never keeps two deny lists. They go at the first session start where the other registered sessions are quiet, or 24 hours after claude-shield first found TokenEconomizer on, and that session start says so in one line. Until then, the line that names the hidden tools still shows. They are not marked kept, so they can be proposed again if you turn TokenEconomizer off. `claude-shield prune restore` keeps working.

The ideas and thresholds of both mechanisms come from [microsoft/TokenEconomizer](https://github.com/microsoft/TokenEconomizer), under the MIT license. No code was copied.

## Headless runs

Interactive Claude Code cannot clear its own context. `claude-shield run "<task>"` does the work in short, fresh sessions through `claude -p` instead. It needs a git repository or a workspace, and the `claude` command in your terminal must be logged in. Headless sessions run in Claude Code's `auto` permission mode (`run.permission_mode`).

1. A clean start: when an earlier `.claude-shield/PLAN.md` is unfinished, with open steps or a handoff next to it, the run asks you to type `archive` or `q`. A finished plan is archived without a question. `--yes` archives without asking.
2. Plan: the plan model runs the `shield-plan` skill and writes `.claude-shield/PLAN.md`. Each step is a checkbox sized for one short session of about 15 tool calls, marked with a level right after its number: `- [ ] 3. [simple] ...`.
3. Plan review: the review model reads only the files the plan names and appends 10 lines at most under `## Review`: wrong assumptions, missing cases, a simpler option, regression risks. A plan with one or two open steps skips this review; a tests step the planner already ticked does not count. `run.plan_review` set to false skips it always.
4. Your approval: you see the plan's summary, the review and the path of the full plan. Type `go` to build it, write your changes in plain words to have the plan model update it, or `q` to stop. A plan you stop is kept, and `claude-shield go` builds it later. `--yes` skips the question.
5. Build sessions: each session works through the open steps. It ends when it has added 60,000 tokens (`run.session_growth_tokens`) or used 30 tool calls (`run.max_tool_calls_per_session`): Claude finishes the step, writes a handoff and ends its turn, and a fresh session continues from it. Past 40 tool calls (30 plus `run.tool_call_grace`, 10), every call is denied except reads, skills and writes in `.claude-shield/`, so the handoff still gets written.
6. Step levels: a `[simple]` step runs on the profile's quick model, a `[normal]` step on its build model and a `[hard]` step on its plan model, each with that model's effort. Consecutive steps of one level share a session. Where the level changes, a fresh session starts on the other model, and the run prints a line such as `Session 2 on haiku: steps 3, 4 (simple).` A step without a mark is normal, so a plan without marks runs on the build model.
7. Tests between sessions: after each build session, claude-shield runs the detected test command of every repository whose code differs from both the start of the run and its last tested state, for 10 minutes at most. A failing command leaves its last 40 lines in `.claude-shield/tmp/tests.log`, or in a log named after its folder in a workspace. The next session reads the result. `run.tests_between_sessions` set to false turns this off, for tests that need a database or a service the run cannot start. When graphify is installed, the code map is also updated after each build session, and the run waits up to 30 seconds for it, so the next session and the final review read the code as it is.
8. Handoffs with disk facts: when a session writes a new handoff, claude-shield appends a section from disk: the time, the plan steps ticked, `git status --short` (40 lines at most) and `git diff --shortstat HEAD`. When the plan has a `## Contract` section naming a shared file, such as an API schema across repositories, the section then says whether that file changed. The test results come last. The model's notes stay above it, tagged verified or unchecked, so the next session reads the real state of the tree next to them. Each handoff is copied to `.claude-shield/history/`.
9. Questions for you: on a terminal, a session's question shows with its choices while the session waits, and your answer goes back to the same session; a line you type on the `❯` row under the live view reaches the session after its running tools, with or without `--yes`. With `--yes`, a question a session asks anyway shows as Not asked, and the session decides or lists it under `## Needs you`. A line sent while no session listens, such as during the final review, or left without Enter when the run ends, shows as Not sent: nothing you type during a run reaches your shell. A handoff with a `## Blocked` or `## Needs you` section stops the build: the run shows the section and asks for your answer, such as an idea number or a direction. A fresh session gets your answer and goes on. `q` stops the run, and `claude-shield resume` continues it later.
10. Repairs: when the build says it is done but tests are red, up to 2 repair sessions get only the red lines and fix the cause. They are told never to weaken, skip or delete a test. Each repair runs one level above the session before it: simple goes to normal, normal to hard, and hard stays hard. Red tests before the build says done do not raise the level, because the plan writes its tests first and they stay red until their step. When the tests are still red after the repairs, the result says so.
11. Final review: the review model reads the changes in read-only mode: `git diff HEAD` up to 80,000 characters, and new files up to 20,000 characters each and 120,000 in all. When something is cut, the review is told which files it did not see whole. It reports real bugs, regressions and missing tests, one line each with file:line. For a plan with one or two open steps, the build model does this review instead. `run.final_review` set to false skips it.
12. The result: you see the outcome, the review, `.claude-shield/DECISIONS.md` and what every session cost: new tokens, cache reads and the price at API rates. A savings estimate follows, then the next step: `/code-review` and `/ship` in Claude, and `claude-shield done` once the branch is merged.

A run allows 13 build sessions (`run.max_rotations`, 12, plus one), and the repair sessions come on top. When the limit is reached, the run stops and says how to continue. Ctrl-C also stops it, and the task memory stays in `.claude-shield/` for `claude-shield resume`. Every run writes its tokens and costs to `.claude-shield/runs/`.

`claude-shield go` builds an existing plan, and `claude-shield resume` continues from the handoff or from the open steps of the plan. `claude-shield ship` runs the same review on your uncommitted changes, then tells you to type `/ship`.

`run.allowed_checks` set to true lets build sessions run the detected test, build and lint commands without a permission prompt. Plan and review sessions never get them. It matters when `run.permission_mode` is `acceptEdits`, where a session could not run `make -s test` without it.

### What a run never does

- It never commits, pushes, or starts `/ship` or `/steward`. Type `/code-review` and `/ship` yourself when the branch is ready.
- It never does what cannot be undone: pushing, deleting data, paying, writing to someone. Those go under `## Needs you`, and the run asks you.
- It never lets TokenEconomizer act in its sessions. Each one gets `TE_DISABLE=1`, so the plugin's pruning never counts a run's sessions and its loop judge makes no model calls outside the run's budget.
- Its sessions get no advisor rule and an empty `advisorModel`, so with the shipped profiles a run never uses Fable. Claude Code's model docs say Fable can bill usage credits instead of your plan's limits, and that `claude -p` bills it without asking.

### Quick tasks

A task of 12 words or fewer that starts with rename, typo, format, reformat, bump, comment, reword, translate or sort, and does not contain the word "and", skips the plan: `claude-shield run "rename getUser to fetchUser"` goes straight to the quick model. `--plan` forces a plan, and `claude-shield quick "..."` forces the quick path.

### The optional shell function

Add this line to your shell profile:

```bash
eval "$(claude-shield shell-init)"
```

Then `claude "a task in words"` runs `claude-shield run`. The function only takes over a single argument that contains a space and does not start with a dash. `claude` alone, `claude <subcommand>` and every flag behave as before, and `claude --no-shield ...` always runs Claude Code itself.

## Task memory and cleanup

Each project keeps its memory in `.claude-shield/` at its root:

```text
.claude-shield/
  PLAN.md         steps of the current task
  DECISIONS.md    reversible choices and why
  HANDOFF.md      where the last session stopped
  EPIC.md         open epic, if any, with its task list
  EPIC_TASK.md    the epic task being run, if any
  history/        every handoff, with its disk facts
  runs/           tokens and cost of every run
  scripts/        checks Claude saved to reuse
  tmp/            throwaway files
  archive/        finished tasks
```

- The hot files (PLAN, DECISIONS, HANDOFF, EPIC, EPIC_TASK) are never removed automatically.
- `claude-shield done` moves the task memory into a dated folder of `archive/`, empties `tmp/` and refreshes the code map. It refuses while plan steps are open, unless you pass `--force`.
- At most once a day, files in `tmp/` older than 7 days (`cleanup.tmp_days`) and archives older than 30 days (`cleanup.archive_days`) are deleted.
- Nothing outside `.claude-shield/` is ever deleted. Leftovers in your tree, such as `debug_*.py`, `*.bak` or `*.orig`, are only listed by `done`.
- claude-shield never deletes Claude Code's transcripts.

## Epics

An epic groups several tasks that share decisions, such as the tickets of one feature.

```bash
claude-shield epic PROJ-142 "Checkout revamp"
```

This opens `.claude-shield/EPIC.md`. While the epic is open, every session is told to read EPIC.md and DECISIONS.md first, `done` keeps DECISIONS.md for the next task and records the finished task in EPIC.md, and archives are not deleted.

`claude-shield epic --run` runs the epic's task list. Write one `- [ ] task` line per task, in order, under `## Tasks` in `.claude-shield/EPIC.md`. Each open task runs like `claude-shield run`, and each of its sessions is told which task it works on ("task 2 of 5") and to leave the others alone. When a task ends with green tests, claude-shield ticks its line, archives its memory and starts the next one. Without `--yes`, each plan waits for your `go`.

The first task that does not finish stops the epic: a refused plan, a question for you, or tests still red after the repairs. Type `claude-shield epic --run` again to continue that task without a new plan. When its plan is already done, its tests run again and it closes only if they pass. A plan you stopped with `q` is built on the next `epic --run`; type `claude-shield done --force` first to give that task a new plan instead. A task you run with `claude-shield run` in between is never taken for the epic's task.

Inside an epic, tasks skip their own final review. One review of all the changes runs at the end, with the decisions and the cost of the whole epic. `claude-shield epic --close` archives EPIC.md and DECISIONS.md and restarts the clock of every archive, so each one keeps its full 30 days from the close.

## How savings are estimated

After its cost, a run prints what claude-shield saved, as an estimate at the API prices in `templates/prices.json` (read from the official pricing page on 2026-11-27).

- Spent is what Claude Code reported for each session, at API prices.
- Fresh sessions: without claude-shield, one conversation would do the whole task. Each later session would also carry what the earlier ones added, up to where it compacts, and re-read it on every request to the model. Those tokens are priced as cache reads of the session's model. Both numbers come from the session's transcript: what a session added is its last request's context less its context at the start, and its requests are counted there.
- Cheaper models: each step on another model than your own Claude Code model, the one you had before claude-shield, is priced at your model, less what it cost. A step that cost more counts against the saving.
- Plan and final reviews are spent, never saved: without claude-shield nobody would run them.
- Interactive conversations are not estimated: claude-shield only warns there, and you choose.

Each finished run adds one line to `~/.claude-shield/savings.jsonl`. `claude-shield savings` sums the last 7 days, and `--days N` changes the period. With rtk installed, it also prints rtk's own count from `rtk gain` for the same calendar days. That count is rtk's measure: it is not priced and stays out of the totals. `claude-shield savings --explain` prints these rules.

## Habits that save tokens

These come from Claude Code's documentation and the Claude blog, read on 2026-11-26. claude-shield does not enforce them.

- Type `@path/to/file` in your message to attach a file, instead of waiting for Claude to search for it and read it.
- Press Esc to stop Claude at once. Type `/rewind` to go back to an earlier point when a path turns out wrong.
- `/context` shows what fills the context, and `/usage` shows your plan's usage.
- Name a session with `/rename` before you clear it, so you can find it again with `/resume`.
- A code intelligence plugin for your language lets Claude jump to symbols instead of searching text, so it reads fewer files.
- Lower the effort with `/effort` for simple tasks. `effortLevel` in your settings is the default.
- Pick the model and the effort at the start of a session. After `/model` in the middle of a conversation, the next request reads the whole conversation with no cache hits.
- Agent teams use about 7 times the tokens of a standard session.
