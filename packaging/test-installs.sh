#!/bin/sh
# Usage: packaging/test-installs.sh <dist-dir> [method...]
#
# Installs claude-shield the way a new user would, each method in a new HOME with new caches under
# one temp folder, and checks the result:
#   - `claude-shield install --no-tools` leaves the program in ~/.claude-shield/bin at this version
#     and records the channel;
#   - `claude-shield doctor` exits 0 (Claude Code is a fake that prints its version);
#   - after the package cache and the download are deleted, the SessionStart hook still answers;
#   - `claude-shield update` names the command for that channel;
#   - `claude-shield uninstall` takes the program, its link and the hooks away.
#
# Methods: archive, npx, pnpm, bunx, omit-optional, brew, npx-upgrade.
# Default: archive npx pnpm bunx omit-optional.
# <dist-dir> holds the release archives, and npm/*.tgz for the npm methods (packaging/npm/build.mjs).
# npx-upgrade publishes the newer version of SHIELD_NEXT_DIST to the local registry, so it always
# runs after the other methods.
#
# Variables:
#   SHIELD_REGISTRY    npm registry to install from. Unset: a local Verdaccio, started here, holds
#                      <dist-dir>/npm/*.tgz.
#   SHIELD_NEXT_DIST   a dist folder of a newer version, with a version.txt such as
#                      "claude-shield 0.1.1": npx-upgrade and brew check the upgrade to it.
#   SHIELD_BREW        the brew program for the brew method.
#   SHIELD_BREW_TAP    the tap to install from (brew method), such as ndekocode/tap, which brew
#                      taps from GitHub. Unset: a local tap whose formula links to <dist-dir>.
#   SHIELD_KEEP        1 keeps the temp folder.
set -eu

here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/.." && pwd)"
dist="$(cd "$1" && pwd)"
shift
methods="${*:-archive npx pnpm bunx omit-optional}"
version="$(sed -n 's/^version = "\(.*\)"$/\1/p' "$root/Cargo.toml" | head -n 1)"
package="@ndekocode/claude-shield"
work="$(mktemp -d "${TMPDIR:-/tmp}/shield-installs.XXXXXX")"
failures=0
registry_pid=""

case "$(uname -s)-$(uname -m)" in
  Darwin-arm64) target=aarch64-apple-darwin ;;
  Darwin-x86_64) target=x86_64-apple-darwin ;;
  Linux-aarch64 | Linux-arm64) target=aarch64-unknown-linux-musl ;;
  Linux-x86_64) target=x86_64-unknown-linux-musl ;;
  *) echo "test-installs.sh: no build for $(uname -s)-$(uname -m)" >&2; exit 1 ;;
esac

finish() {
  if [ -n "$registry_pid" ]; then
    kill "$registry_pid" 2>/dev/null || true
    wait "$registry_pid" 2>/dev/null || true
  fi
  if [ "${SHIELD_KEEP:-0}" = 1 ] || [ "$failures" -gt 0 ]; then
    echo "Logs and homes kept in $work"
  else
    rm -rf "$work"
  fi
}
trap finish EXIT

check() {
  label="$1"
  shift
  if "$@"; then
    echo "ok    $method: $label"
  else
    echo "FAIL  $method: $label"
    failures=$((failures + 1))
  fi
}

# Links to the programs a method needs, so PATH holds them and no other program of this machine
# (the folder of node often holds many).
link_tools() {
  for program in node npm npx pnpm bun bunx; do
    found="$(command -v "$program" || true)"
    if [ -n "$found" ]; then
      ln -s "$found" "$base/tools/$program"
    fi
  done
}

# A new HOME, caches and a fake Claude Code for one method; `in_home` runs a command there with
# only these variables set. Homebrew's bin joins PATH in the brew method, as its install does.
new_home() {
  base="$work/$method"
  home="$base/home"
  mkdir -p "$home" "$base/bin" "$base/tools" "$base/tmp" "$base/cache"
  printf '#!/bin/sh\necho "2.1.0 (Claude Code)"\n' > "$base/bin/claude"
  chmod 755 "$base/bin/claude"
  link_tools
  path="$home/.local/bin:$base/bin:$base/tools:/usr/bin:/bin"
}

# Runs from the new HOME, so no project of this machine is in view.
in_home() {
  (cd "$home" && in_home_here "$@")
}

in_home_here() {
  env -i HOME="$home" PATH="$path" TMPDIR="$base/tmp" LANG=C.UTF-8 TERM=dumb \
    XDG_CACHE_HOME="$base/cache" XDG_DATA_HOME="$base/cache/data" XDG_CONFIG_HOME="$base/config" \
    npm_config_cache="$base/cache/npm" npm_config_registry="${registry:-}" npm_config_userconfig="$work/npmrc" \
    pnpm_config_registry="${registry:-}" BUN_CONFIG_REGISTRY="${registry:-}" BUN_INSTALL_CACHE_DIR="$base/cache/bun" \
    HOMEBREW_NO_AUTO_UPDATE=1 HOMEBREW_NO_ANALYTICS=1 HOMEBREW_NO_ENV_HINTS=1 \
    "$@"
}

installed_version_is() {
  shown="$(in_home "$home/.claude-shield/bin/claude-shield" --version 2>&1)"
  [ "$shown" = "claude-shield $1" ]
}

manifest_has() {
  grep -q "\"$1\": \"$2\"" "$home/.claude-shield/installed.json"
}

manifest_lacks() {
  ! grep -q "\"$1\":" "$home/.claude-shield/installed.json"
}

doctor_passes() {
  in_home "$home/.claude-shield/bin/claude-shield" doctor > "$base/doctor.txt" 2>&1
}

# The first claude-shield command under SessionStart in settings.json (pretty-printed, one key per
# line), with its JSON escapes undone. awk and sed, so the check runs where node is missing.
session_start_command() {
  awk '/"SessionStart"/ { found = 1 } found && /"command":/ && /claude-shield/ { print; exit }' "$1" |
    sed -e 's/^[^:]*: "//' -e 's/",*$//' -e 's/\\"/"/g' -e 's/\\\\/\\/g'
}

# The SessionStart command from settings.json, run as Claude Code runs it, in a new project.
hook_answers() {
  settings="$home/.claude/settings.json"
  if [ ! -f "$settings" ]; then
    return 1
  fi
  command="$(session_start_command "$settings")"
  project="$base/project"
  mkdir -p "$project"
  payload="{\"hook_event_name\":\"SessionStart\",\"session_id\":\"install-test\",\"cwd\":\"$project\",\"source\":\"startup\"}"
  echo "$payload" | (cd "$project" && in_home_here /bin/sh -c "$command") > "$base/hook.txt" 2>&1
  grep -q 'claude-shield' "$base/hook.txt"
}

update_says() {
  in_home "$home/.claude-shield/bin/claude-shield" update > "$base/update.txt" 2>&1 || true
  grep -qF "$1" "$base/update.txt"
}

# The caches and the download go, as a cache cleaner would take them; the config folder stays
# (Homebrew keeps its list of trusted taps there).
forget_downloads() {
  rm -rf "$base/cache" "$base/tmp" "$base/unpacked"
  mkdir -p "$base/tmp"
}

# `claude-shield` as the terminal finds it on PATH: the link in ~/.local/bin, or Homebrew's bin.
uninstall_removes_everything() {
  in_home claude-shield uninstall > "$base/uninstall.txt" 2>&1 || return 1
  if [ -e "$home/.claude-shield/bin/claude-shield" ]; then
    return 1
  fi
  if [ -e "$home/.local/bin/claude-shield" ]; then
    return 1
  fi
  ! grep -q 'claude-shield' "$home/.claude/settings.json"
}

common_checks() {
  check "the program in ~/.claude-shield/bin is $version" installed_version_is "$version"
  check "doctor passes" doctor_passes
  forget_downloads
  check "the hook answers after the download is deleted" hook_answers
  check "update says: $1" update_says "$1"
}

start_registry() {
  if [ -n "${SHIELD_REGISTRY:-}" ]; then
    registry="$SHIELD_REGISTRY"
    : > "$work/npmrc"
    return
  fi
  port=4873
  registry="http://127.0.0.1:$port/"
  mkdir -p "$work/registry"
  cp "$here/test/verdaccio.yaml" "$work/registry/config.yaml"
  env npm_config_cache="$work/registry/npm-cache" npx --yes verdaccio@6 \
    --config "$work/registry/config.yaml" --listen "127.0.0.1:$port" > "$work/registry/log.txt" 2>&1 &
  registry_pid=$!
  tries=0
  until node -e 'fetch(process.argv[1]).then((r) => process.exit(r.ok ? 0 : 1), () => process.exit(1))' "${registry}-/ping" 2>/dev/null; do
    tries=$((tries + 1))
    if [ "$tries" -gt 120 ]; then
      echo "test-installs.sh: Verdaccio did not start, see $work/registry/log.txt" >&2
      exit 1
    fi
    sleep 1
  done
  # A test user of this local registry only, so npm sends a token with each publish.
  token="$(node -e '
    const [registry] = process.argv.slice(1);
    const body = JSON.stringify({ name: "install-test", password: "install-test" });
    const headers = { "content-type": "application/json" };
    fetch(`${registry}-/user/org.couchdb.user:install-test`, { method: "PUT", body, headers })
      .then((r) => r.json())
      .then((json) => process.stdout.write(json.token));
  ' "$registry")"
  printf '//127.0.0.1:%s/:_authToken=%s\n' "$port" "$token" > "$work/npmrc"
  publish_packages "$dist"
}

# With the script a release runs, so the local registry gets the packages in the same order.
publish_packages() {
  npm_config_registry="$registry" npm_config_userconfig="$work/npmrc" \
    npm_config_cache="$work/registry/npm-cache" "$here/npm/publish.sh" "$1/npm" \
    > "$work/registry/publish.txt" 2>&1 || {
    echo "test-installs.sh: publishing $1/npm failed, see $work/registry/publish.txt" >&2
    exit 1
  }
}

run_archive() {
  mkdir -p "$base/unpacked"
  tar -xzf "$dist/claude-shield-$target.tar.gz" -C "$base/unpacked"
  check "install from the unpacked archive" in_home "$base/unpacked/claude-shield-$target/claude-shield" install --no-tools
  check "no channel recorded" manifest_lacks channel
  common_checks "Download the latest release from https://github.com/NdekoCode/claude-shield/releases/latest"
  check "claude-shield uninstall removes it" uninstall_removes_everything
}

run_npx() {
  check "npx $package install" in_home npx --yes "$package" install --no-tools
  check "channel npm, runner npm" manifest_has runner npm
  common_checks "npx $package@latest install"
  check "claude-shield uninstall removes it" uninstall_removes_everything
}

run_npx_upgrade() {
  if [ -n "${SHIELD_REGISTRY:-}" ] || [ -z "${SHIELD_NEXT_DIST:-}" ]; then
    echo "test-installs.sh: npx-upgrade needs SHIELD_NEXT_DIST and the local registry." >&2
    exit 2
  fi
  next="$(sed -n 's/^claude-shield \(.*\)$/\1/p' "$SHIELD_NEXT_DIST/version.txt")"
  check "npx $package install" in_home npx --yes "$package" install --no-tools
  check "the program in ~/.claude-shield/bin is $version" installed_version_is "$version"
  publish_packages "$SHIELD_NEXT_DIST"
  check "npx $package@latest install upgrades" in_home npx --yes "$package@latest" install --no-tools
  check "the program in ~/.claude-shield/bin is $next" installed_version_is "$next"
  check "doctor passes after the upgrade" doctor_passes
}

run_pnpm() {
  check "pnpm dlx $package install" in_home pnpm dlx "$package" install --no-tools
  check "channel npm, runner pnpm" manifest_has runner pnpm
  common_checks "pnpm dlx $package@latest install"
  check "claude-shield uninstall removes it" uninstall_removes_everything
}

run_bunx() {
  check "bunx $package install" in_home bunx "$package" install --no-tools
  check "channel npm, runner bun" manifest_has runner bun
  common_checks "bunx $package@latest install"
  check "claude-shield uninstall removes it" uninstall_removes_everything
}

omit_refused() {
  mkdir -p "$base/project"
  in_home npm install --prefix "$base/project" --omit=optional "$package" > "$base/npm-install.txt" 2>&1
  ! in_home "$base/project/node_modules/.bin/claude-shield" install --no-tools > "$base/shim.txt" 2>&1 &&
    grep -q 'install again without --omit=optional' "$base/shim.txt"
}

run_omit_optional() {
  check "without optional packages the launcher says how to fix it" omit_refused
}

brew_has_no_link() {
  [ ! -e "$home/.local/bin/claude-shield" ]
}

# `claude-shield` as the terminal finds it on PATH, which is Homebrew's after a brew install.
path_command_installs() {
  in_home claude-shield install --no-tools
}

# The formula of the newer dist written into the tap, as `brew update` would bring it, then
# `brew upgrade claude-shield` with the short name that the update text gives. The tap's own
# formula comes back afterwards, so the next run starts from the same tap.
brew_upgrades() {
  tap_folder="$(in_home "$brew" --repo "$tap")"
  "$here/brew/formula.sh" "$next" "file://$SHIELD_NEXT_DIST" "$SHIELD_NEXT_DIST/checksums.txt" \
    > "$tap_folder/Formula/claude-shield.rb"
  status=0
  in_home "$brew" upgrade --quiet claude-shield || status=1
  git -C "$tap_folder" checkout --quiet -- Formula/claude-shield.rb
  return "$status"
}

# After `brew upgrade`, the new program in Homebrew's bin sees the older copy in ~/.claude-shield.
doctor_names_install() {
  in_home claude-shield doctor > "$base/doctor-after-upgrade.txt" 2>&1 || true
  grep -qF 'claude-shield install' "$base/doctor-after-upgrade.txt"
}

brew_has_claude_shield() {
  in_home "$brew" list --formula claude-shield > /dev/null 2>&1
}

# A git repository holding the formula of <dist-dir>, with file:// links to its archives.
make_local_tap() {
  tap_source="$work/tap"
  mkdir -p "$tap_source/Formula"
  "$here/brew/formula.sh" "$version" "file://$dist" "$dist/checksums.txt" \
    > "$tap_source/Formula/claude-shield.rb"
  git -C "$tap_source" init --quiet
  git -C "$tap_source" add Formula
  git -C "$tap_source" -c user.name=install-test -c user.email=install-test@localhost \
    commit --quiet --message "claude-shield $version"
}

run_brew() {
  brew="$SHIELD_BREW"
  tap="${SHIELD_BREW_TAP:-shield-test/local}"
  formula="$tap/claude-shield"
  # The test removes what it installs, so it never runs on a Homebrew that already has it.
  if brew_has_claude_shield; then
    echo "FAIL  brew: $brew already has claude-shield; the test needs a Homebrew without it."
    failures=$((failures + 1))
    return
  fi
  if [ -z "${SHIELD_BREW_TAP:-}" ]; then
    make_local_tap
    check "brew tap $tap from <dist-dir>" in_home "$brew" tap --quiet "$tap" "$tap_source"
  fi
  check "brew install $formula" in_home "$brew" install --quiet "$formula"
  check "brew test" in_home "$brew" test "$formula"
  path="$("$brew" --prefix)/bin:$path"
  check "claude-shield install from Homebrew's bin" path_command_installs
  check "channel brew" manifest_has channel brew
  check "no link in ~/.local/bin" brew_has_no_link
  common_checks "brew upgrade claude-shield"
  if [ -n "${SHIELD_NEXT_DIST:-}" ]; then
    next="$(sed -n 's/^claude-shield \(.*\)$/\1/p' "$SHIELD_NEXT_DIST/version.txt")"
    check "brew upgrade claude-shield" brew_upgrades
    check "doctor after the upgrade says to run claude-shield install" doctor_names_install
    check "claude-shield install after the upgrade" path_command_installs
    check "the program in ~/.claude-shield/bin is $next" installed_version_is "$next"
    check "doctor passes after the upgrade" doctor_passes
  fi
  check "claude-shield uninstall removes it" uninstall_removes_everything
  check "brew uninstall claude-shield" in_home "$brew" uninstall --quiet claude-shield
  if [ -z "${SHIELD_BREW_TAP:-}" ]; then
    in_home "$brew" untap --quiet "$tap" > /dev/null 2>&1 || true
  fi
}

# npx-upgrade goes last: the newer version it publishes would reach the methods after it.
ordered=""
upgrade=""
for method in $methods; do
  if [ "$method" = npx-upgrade ]; then
    upgrade="$method"
  else
    ordered="$ordered $method"
  fi
done
methods="${ordered# } $upgrade"

for method in $methods; do
  new_home
  case "$method" in
    npx | pnpm | bunx | omit-optional | npx-upgrade)
      if [ -z "${registry:-}" ]; then
        start_registry
      fi
      ;;
  esac
  case "$method" in
    archive) run_archive ;;
    npx) run_npx ;;
    npx-upgrade) run_npx_upgrade ;;
    pnpm) run_pnpm ;;
    bunx) run_bunx ;;
    omit-optional) run_omit_optional ;;
    brew) run_brew ;;
    *) echo "test-installs.sh: unknown method $method" >&2; exit 2 ;;
  esac
done

if [ "$failures" -gt 0 ]; then
  echo "$failures check(s) failed."
  exit 1
fi
echo "All checks passed for: $methods ($target, claude-shield $version)."
