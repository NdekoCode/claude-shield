# @ndekocode/claude-shield

Token-saving guardrails and multi-session runs for [Claude Code](https://code.claude.com).

```bash
npx @ndekocode/claude-shield install
```

`pnpm dlx @ndekocode/claude-shield install` and `bunx @ndekocode/claude-shield install` work the same way. The install copies the program to `~/.claude-shield/bin`, so your hooks keep working after the package cache is cleaned.

To update, run the same command with `@latest`: `npx @ndekocode/claude-shield@latest install`.

The unscoped package `claude-shield` on npm is a different project.

This package holds a small Node launcher. The program itself comes from one of the platform packages (`@ndekocode/claude-shield-darwin-arm64`, `-darwin-x64`, `-linux-arm64`, `-linux-x64`), which your package manager picks for your machine.

Documentation, other install methods and the source: https://github.com/NdekoCode/claude-shield
