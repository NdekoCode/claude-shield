# Contributing to claude-shield

Thanks for taking the time to help. Bug reports, fixes and small focused features are all welcome. For a larger change, open an issue first so we can agree on the approach before you write the code.

## Build and test

You need macOS or Linux, Rust 1.89 or newer and git. Claude Code is not needed to run the tests. The npm launcher has its own tests, which need Node.js 18 or newer:

```bash
node --test packaging/npm/cli.test.js
```

```bash
cargo test
```

```bash
cargo clippy --all-targets -- -D warnings
```

They must pass before a pull request is merged, and CI runs them on Linux and macOS with Rust 1.89.

The suite runs every hook the way Claude Code does, installs into a temporary HOME, and drives `claude-shield run` with a fake `claude` that plays a script. It never reads or writes your real `~/.claude` or `~/.claude-shield`.

A few tests need more than a plain process:

- The terminal-prompt test opens a pseudo-terminal. It skips itself when the system refuses one, as Claude Code's sandbox does, so run the suite from a normal terminal to cover it.
- The signal tests wait for a child process to move on. On a heavily loaded machine they give it up to 10 seconds; a failure there is worth one rerun before you dig in.

`make test` passes `--offline` to cargo, which only works once the crates are in your local cache. Use `cargo test` on a fresh clone, or `make test CARGO_FLAGS=`.

To try your build for real, run `./install.sh` from your checkout. `./uninstall.sh` puts your Claude Code settings back.

## Install tests

The release archives, the npm packages and the Homebrew formula are made from one `dist/` folder. To make it, add the Rust targets once, then build the four archives:

```bash
rustup target add aarch64-apple-darwin x86_64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl
```

```bash
for target in aarch64-apple-darwin x86_64-apple-darwin aarch64-unknown-linux-musl x86_64-unknown-linux-musl; do packaging/archive.sh "$target" dist; done
```

```bash
packaging/checksums.sh dist
```

```bash
node packaging/npm/build.mjs dist
```

The Linux targets link with the `rust-lld` that ships with Rust (`.cargo/config.toml`), so no cross toolchain is needed. Building the Mac archives needs a Mac.

`packaging/test-installs.sh dist` then installs claude-shield the way a new user would, with npx, pnpm dlx, bunx and the unpacked archive, each in a new HOME with new caches, and checks the install, `doctor`, the hook, `update` and `uninstall`. The npm methods install from a local [Verdaccio](https://verdaccio.org) registry that the script starts, so nothing is published. Name the methods to run fewer or more of them; the comment at the top of the script lists them and its variables. The brew method needs `SHIELD_BREW` set to a Homebrew that does not have claude-shield, best a throwaway one.

To run the same test on Linux, in a new container:

```bash
packaging/test-installs-docker.sh node:24-bookworm-slim linux/arm64 dist archive npx pnpm bunx omit-optional
```

## Cutting a release

The release workflow (`.github/workflows/release.yml`) runs on a `v<version>` tag. It checks that the tag matches `Cargo.toml`, builds the four archives, runs the install tests on new macOS and Linux runners, then publishes the GitHub release, the npm packages and the Homebrew formula. Run by hand from the Actions tab, it is a dry run: it builds and tests, and publishes nothing.

1. Set the new version in `Cargo.toml`, run `cargo build` so `Cargo.lock` follows, and commit.
2. Optionally, run the Release workflow by hand on that commit.
3. Tag the commit and push the tag:

```bash
git tag v0.2.0
```

```bash
git push origin v0.2.0
```

One-time setup, before the first release:

- **Homebrew tap.** Create the public repository `NdekoCode/homebrew-tap` with a README, so it has a default branch. Make a fine-grained token with read and write access to its contents only, and save it in this repository as the Actions secret `HOMEBREW_TAP_TOKEN`. Without the secret, the workflow skips the tap.
- **npm.** Trusted publishing can only be set on a package that exists, so the first version of the five packages is published by hand, after the GitHub release exists: `gh release download v<version> --dir dist`, then `node packaging/npm/build.mjs dist`, `npm login` and `packaging/npm/publish.sh dist/npm`. Then, on npmjs.com, add a trusted publisher to each of the five packages (GitHub Actions, repository `NdekoCode/claude-shield`, workflow `release.yml`) and set the repository variable `NPM_TRUSTED_PUBLISHING` to `true`. Until then, the workflow skips npm.

`packaging/npm/publish.sh` skips a version the registry already has, and the release and tap steps can run again, so a release that failed halfway is finished by running the failed job again.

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
