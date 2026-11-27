---
name: shield-plan
description: Plan a non-trivial code change before writing any code. Reads the touched files, explains how they work now, writes .claude-shield/PLAN.md with two options and a recommendation, writes the failing tests first, then waits for "go". Use before any change that touches more than one file or risks a regression.
argument-hint: <what you want built or fixed>
---
I want: $ARGUMENTS

Don't write any implementation code yet.

1. Read the files this touches. Run `graphify query "<question>" --budget 1500` first when graphify-out/ exists. Use the shield-scout agent when more than 3 files are involved. Tell me in 3 lines or fewer how it works now.
2. If anything is unclear, ask me. Don't guess.
3. Write .claude-shield/PLAN.md:
   - Goal: one sentence.
   - Option A and Option B: what changes, in which files, in what order. One line each on cost and risk.
   - Recommendation: the option you pick and why, in two sentences at most.
   - What could break, and how each risk gets checked.
   - Tests: the tests you write first, and which ones must fail until the work is done.
   - Steps: numbered checkboxes (`- [ ] 1. ...`), each small enough for one short session (about 15 tool calls) and each with its own check. Tick a step (`- [x]`) as soon as it is done and checked.
   - Mark each step with its level right after its number (`- [ ] 1. [simple] ...`): `[simple]` when the plan already names the files and the change, `[normal]` for ordinary code with its tests, `[hard]` for design choices, tricky invariants, security, concurrency or data migration. A claude-shield run builds simple steps on a cheaper model and hard steps on the strongest one.
   - When the change spans several repos: a `## Contract` section that names, in backticks, the real file defining what they share (an API spec, a schema, a shared types file), with its path from this folder. Never summarize the contract: point at the file. Order the steps API side first, then each client, one repo per session. Each handoff then says whether that file changed.
4. Critique the plan once. Look for a wrong assumption, a missing case, or a simpler path. Fix the plan when you find one.
5. Write the tests first. Run them with quiet output and confirm the expected ones fail.
6. Show me the recommendation in the claude-shield answer style. The last line asks me for "go" or for changes.

We change the plan until it's right. When I say go, follow it step by step and give mechanical steps to the shield-builder agent. If it goes wrong halfway, stop and tell me what broke and what you suggest.
