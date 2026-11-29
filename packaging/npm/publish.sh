#!/bin/sh
# Usage: packaging/npm/publish.sh <npm-dir> [npm publish argument...]
#
# Publishes the tarballs that packaging/npm/build.mjs packed into <npm-dir>: the four platform
# packages first and the main package last, so the main package never names a version the registry
# lacks. A version the registry already has is skipped, so a release that failed halfway can run
# this again. The registry and the login come from npm's own settings: npm_config_registry and
# npm_config_userconfig, or trusted publishing in GitHub Actions.
set -eu

npm_dir="$1"
shift

# name@version, read from the package.json inside a tarball.
spec_of() {
  tar -xOzf "$1" package/package.json | node -e '
    const manifest = JSON.parse(require("fs").readFileSync(0, "utf8"));
    process.stdout.write(`${manifest.name}@${manifest.version}`);
  '
}

for tarball in \
  "$npm_dir"/ndekocode-claude-shield-darwin-*.tgz \
  "$npm_dir"/ndekocode-claude-shield-linux-*.tgz \
  "$npm_dir"/ndekocode-claude-shield-[0-9]*.tgz; do
  spec="$(spec_of "$tarball")"
  if npm view "$spec" version > /dev/null 2>&1; then
    echo "$spec is already published."
    continue
  fi
  npm publish "$tarball" --access public "$@"
  echo "$spec published."
done
