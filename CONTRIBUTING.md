# Contributing to claude-shield

Thanks for taking the time to help. Bug reports, fixes and small focused features are all welcome. For a larger change, open an issue first so we can agree on the approach before you write the code.

## Build and test

You need macOS or Linux, Rust 1.89 or newer and git. Claude Code is not needed to run the tests.

```bash
cargo test
```

```bash
cargo clippy --all-targets -- -D warnings
```

Both must pass before a pull request is merged, and CI runs them on Linux and macOS with Rust 1.89.

The suite runs every hook the way Claude Code does, installs into a temporary HOME, and drives `claude-shield run` with a fake `claude` that plays a script. It never reads or writes your real `~/.claude` or `~/.claude-shield`.

A few tests need more than a plain process:

- The terminal-prompt test opens a pseudo-terminal. It skips itself when the system refuses one, as Claude Code's sandbox does, so run the suite from a normal terminal to cover it.
- The signal tests wait for a child process to move on. On a heavily loaded machine they give it up to 10 seconds; a failure there is worth one rerun before you dig in.

`make test` passes `--offline` to cargo, which only works once the crates are in your local cache. Use `cargo test` on a fresh clone, or `make test CARGO_FLAGS=`.

To try your build for real, run `./install.sh` from your checkout. `./uninstall.sh` puts your Claude Code settings back.

## Where things live

- `src/hook.rs` handles the Claude Code hook events; `src/orchestrator.rs` runs the headless sessions of `claude-shield run`.
- `templates/` holds the rules, skills, agents, default config and prices. They are compiled into the binary, so a change there is a change in behaviour. The hook messages are also pinned by `tests/fixtures/rules.json`.
- `tests/` holds the integration tests, with shared helpers in `tests/common/`.
- [docs/design.md](docs/design.md) explains why the main pieces work the way they do. Read it before you change a guard or the session splitting.

## Code style

- One operation per line. Split a dense expression into named steps.
- A condition with more than one `&&` or `||` gets each part named first.
- A comment says what the code cannot: a reason, an invariant, an outside fact (a std, OS, git or Claude Code behaviour) or a measured number. Every `unsafe` block has a `// SAFETY:` comment.
- The tree is not formatted with rustfmt. Do not reformat lines you do not change.
- Code, comments, docs and commit messages are in English.

## Commits and pull requests

- One logical change per commit, with its tests in the same commit. Each commit builds and passes the tests on its own.
- Titles follow Conventional Commits (`feat:`, `fix:`, `docs:`, `test:`, `refactor:`) and describe one change, without "and".
- A pull request says what changes for the user and why. Mention any test you changed and why.

## Reporting a security problem

Please do not open a public issue. See [SECURITY.md](SECURITY.md).
