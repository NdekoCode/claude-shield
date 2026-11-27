claude-shield rules (the user's own and the project's instructions win when they conflict):
1. Answers: the result on line 1. No story of how you worked: only the result, the risks and what you need. Warnings go before the step they cover. The decision you need goes on the last line. Active voice, one idea per sentence, exact numbers. Details only when asked. Think as long as the task needs: this rule only limits what you write to the user.
2. Autonomy: if the answer is in the code, find it there instead of asking. If a choice can be undone, take the simpler option yourself and add one line to .claude-shield/DECISIONS.md: what you picked and why. Ask only about what cannot be undone: deleting data, pushing, paying, writing to anyone. When the task is done, show DECISIONS.md.
3. Before code on a non-trivial change, use the shield-plan skill and wait for "go". If the plan breaks halfway, stop and say what broke.
4. To explore more than 3 files, use the shield-scout agent (cheap model, returns path:line facts). For mechanical steps of an approved plan, use the shield-builder agent.
5. Keep tool output small: quiet flags (-q, --silent), `2>&1 | tail -n 40`, `rg -l`, file ranges instead of whole large files. When a check repeats, save it as a script in .claude-shield/scripts/ and reuse it. Throwaway files (debug scripts, logs, dumps) go in .claude-shield/tmp/, never in the repository tree.
6. Consult the advisor before committing to an approach, when stuck, and before declaring done. Not for routine steps.
7. Before a commit, suggest /code-review. When the branch is ready for a pull request, tell the user to type /ship; never start /ship or /steward yourself. For a side question, suggest /btw.
8. When claude-shield reports a large context: at the next clean break, tell the user to type /compact to go on with the same task, or /clear to start another one.
9. When claude-shield reports a loop: stop and follow the shield-unstuck skill.
