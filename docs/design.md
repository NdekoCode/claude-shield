# Design decisions

This page explains why claude-shield works the way it does. Each entry says what claude-shield does, then why. What each part does in a session is in [how-it-works.md](how-it-works.md); the commands are in [commands.md](commands.md) and the settings in [configuration.md](configuration.md).

## How it plugs into Claude Code

- claude-shield puts no `claude` wrapper on your PATH, and the shell function from `claude-shield shell-init` is opt-in. Claude Code's native installer owns the `claude` link, and the desktop app never goes through a shell, so a wrapper there would be overwritten or skipped.
- The rules reach Claude through the SessionStart hook, and claude-shield never writes `~/.claude/CLAUDE.md`, so your own file stays yours. The rtk and graphify installs add their own lines there.
- claude-shield leaves a `settings.json` it cannot parse alone, and backs the file up before every write. Every edit it makes there can then be undone.
- Its hook entries carry a marker, and each key it sets is recorded with the value you had before. Uninstall removes exactly those entries and puts each value back, unless you changed the key since.
- Every hook command starts with `test -x "<program>" || exit 0`. Without that guard, a deleted or half-updated install would make the shell fail with code 127, and Claude Code would report a hook error on every event.
- The hook fails open: any error or panic goes to `~/.claude-shield/logs/hook-errors.log`, and the hook exits 0 with no output. A bug in claude-shield can never block a session.

## The rules

- The rules open by saying that your instructions and the project's win when they conflict. They add defaults and leave your CLAUDE.md files untouched.
- Headless sessions get the rules without the advisor rule. A run has its own plan review and final review, and each advisor call sends the whole conversation to another model.
- The PreCompact hook asks for the summary as a handoff: the goal, what is done and how it was checked, the decisions, what failed, the files touched and the exact next step. The context after compaction remembers nothing else.

## Splitting sessions

- Interactive Claude Code cannot clear its own context, so claude-shield only warns there and tells you when to type `/compact` or `/clear`. `claude-shield run` splits the work into short headless sessions that it starts fresh itself.
- The size check counts tokens, read from the latest usage in the transcript, because hook input carries no context size. A count of tool calls says little about size: 18 calls can add 5k tokens or 150k.
- The meter reads the last main inference of a turn. When a turn calls the advisor, the transcript's totals add up every inference of that turn, which doubled the real size.
- A resumed or forked conversation keeps its old usage for the meter. Its context really is that large, and the cold-cache warning matters most there.
- The compaction window comes from the documented sources: `CLAUDE_CODE_AUTO_COMPACT_WINDOW`, then `autoCompactWindow` in the settings files. The percentage override variable is not read.
- The compaction point, about 33,000 tokens below the window, was measured from automatic compactions in real transcripts. The docs give no number, so a later Claude Code may move it.
- A model with the 1M context and no window set has no fixed compaction point. The docs only say "about 967k", and the growth warning comes hundreds of thousands of tokens before any share of that would.
- After `/clear`, a handoff written in the last hour is read on its own, and an older one is only offered. A `/clear` meant for a new topic is then never taken over by a stale run.
- The tool-call budget of 30 calls, plus a grace of 10, exists only in headless runs. There a fresh session costs you nothing, while cutting an interactive session short would interrupt you.

## The guards

- Hook input has no exit code field, so the loop breaker counts PostToolUseFailure events and fingerprints each error. A changing error counts as progress, so a red test phase does not trip it.
- The fingerprint ignores timings, clocks, hex values and temporary paths, so two runs of one failure match. Your own denials and interruptions never count.
- The noise guard denies a noisy command and suggests a quieter one. Rewriting the command through `updatedInput` would change commands behind your back, and a deny never approves anything by itself.
- The suggestion adds `set -o pipefail`, which keeps the exit code through `tail`. cargo gets `--message-format=short` and `npx tsc` gets `--pretty false`, so the 40 lines `tail` keeps hold 40 diagnostics.
- The noise guard stays off when rtk's hook is present. rtk already compresses the same output, and two filters would fight.
- claude-shield leaves `idleCompaction` alone. Changing it would trade the cold-cache warning for a silent summary of your conversation.

## Project setup and the code map

- `.claude-shield/` holds its own `.gitignore` with `*` in it, and `graphify-out/` goes into `.git/info/exclude`. No tracked file changes, and `DECISIONS.md` stays private unless you copy it out.
- The code map builds with `graphify update --no-cluster`. `graphify extract` calls an LLM and costs tokens, which defeats the purpose.
- The map job runs in the background at low priority, in a session of its own. It outlives the hook, and nobody waits for it.
- A headless run refreshes the map after each build session and waits for it, up to 30 seconds. Otherwise the next session or the final review would explore with a map of the old code.
- Companion tools install through package managers only. No downloaded shell script ever runs.

## Task memory and cleanup

- Cleanup goes by archive and age: `claude-shield done` moves a task's memory into `archive/`, and age deletes throwaway files and old archives. A full wipe between sessions would lose decisions and make the next session guess.
- Nothing outside `.claude-shield/` is deleted. `claude-shield done` only lists the leftovers it finds in your tree, such as `*.bak` or `debug_*` files.
- Before a fresh session starts, claude-shield appends facts from disk to the handoff: the ticked steps, `git status` and the diff size. The next session then trusts the tree over the previous model's memory.
- Claude Code transcripts are never purged. Claude Code's own `cleanupPeriodDays` setting owns them.
- Archives stay while an epic is open, and closing the epic restarts their 30 days. The epic's finished tasks stay readable for its whole life.

## The headless run's safety limits

- The run never commits, pushes or starts `/ship` or `/steward`. Those actions reach other people and cannot be undone, so a session lists them under `## Needs you` in the handoff and the run asks you.
- After 40 tool calls (30 plus the grace of 10), every call is denied except reads, the Skill tool and edits inside `.claude-shield/`. The session can still write its handoff, and the deny message asks for the `shield-handoff` skill.
- Headless sessions start with an empty `advisorModel`, so a run never uses Fable. Claude Code's model docs say Fable can bill usage credits instead of your plan's limits, and `claude -p` bills it without asking.
- A `haiku` step in plan mode gets the full Haiku model id. In plan mode, Claude Code runs another model for the bare `haiku` alias, and a Haiku review once ran on Sonnet at 20 times the cost.
- At each handoff, the plan's contract file is compared with its hash from the last handoff, kept in `.claude-shield/contract.json`. A contract path outside the project or workspace root is ignored, so a plan cannot make claude-shield read files elsewhere.
- Each claude session leads its own process group, and Ctrl-C, a closed terminal or `kill` stops the whole group. No session keeps running or spending after you stop the run.
- Headless sessions have no controlling terminal, so a password or yes/no prompt fails at once. Otherwise it would stop the session in the background, unseen, for good.

## Workspaces of several repos

- A workspace is a folder outside any repo that holds repos. The scan looks inside every folder that is not a repo, two levels deep, since layouts vary, and caps of 200 folders and 20 repos keep it short.
- `.claude-shield/` lives at the workspace root only, and each repo's graph lock lives in its `locks/` folder. Nothing is written into the repos, except `graphify-out/` in each repo's local `.git/info/exclude`.
- The session start lists each repo's test command only, for at most 12 repos. Build and lint commands stay in `.claude-shield/project.json`, which keeps the session start short.
- `claude-shield init` sets a folder of repos up as a workspace, the way a session does. Treating the folder as one project would start one code map over every repo at once.
- Each repo gets its own code map the first time a session touches one of its files. The notice about it is said once per repo and session, and `/clear` and compaction reset it, because the new context no longer holds it.
- A review shares one size budget across repos, in name order: the first changed repos are shown whole, and later ones are cut first. The review prompt then never grows with the number of repos.
- Handoff facts share one budget of 40 `git status` lines across repos in the same way. A repo past the budget still shows its change count.

## Implementation choices

- One compiled program serves both the commands and the hooks. The hook runs on every tool call and is the only part you wait on, so it has to start fast.
- The install copies the program into `~/.claude-shield/bin`, so `cargo clean` or a moved checkout never breaks the hooks. The copy goes through a temporary name and a rename, since macOS kills a signed binary whose file changed in place.
- The default config, the session rules, the skills and the agents are compiled into the program with `include_str!`. A program that could not find `templates/` would otherwise run on an empty config and stay silent.
- chrono handles dates. The hook needs local time stamps, and the `time` crate refuses the local offset in some threaded cases on Unix.
- claude-shield runs on macOS and Linux. It stops a run's sessions through Unix process groups and signals, and it is not built for Windows.
