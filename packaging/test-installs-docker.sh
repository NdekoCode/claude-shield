#!/bin/sh
# Usage: packaging/test-installs-docker.sh <image> <platform> <dist-dir> [method...]
#
# Runs packaging/test-installs.sh in a new container of <image> for <platform> (linux/arm64 or
# linux/amd64), with this checkout and <dist-dir> mounted read-only, so each Linux install is
# proven on a machine that never saw claude-shield. When a method needs pnpm or bun, npm installs
# it in the container first. SHIELD_NEXT_DIST, when set, is mounted too. The brew method uses the
# Homebrew of the homebrew/brew image.
set -eu

image="$1"
platform="$2"
here="$(cd "$(dirname "$0")" && pwd)"
root="$(cd "$here/.." && pwd)"
dist="$(cd "$3" && pwd)"
shift 3
methods="$*"

setup=""
case " $methods " in
  *" pnpm "*) setup="$setup npm install --global --silent pnpm &&" ;;
esac
case " $methods " in
  *" bunx "*) setup="$setup npm install --global --silent bun &&" ;;
esac

set -- --rm --platform "$platform" --volume "$root:/src:ro" --volume "$dist:/dist:ro"
if [ -n "${SHIELD_NEXT_DIST:-}" ]; then
  next="$(cd "$SHIELD_NEXT_DIST" && pwd)"
  set -- "$@" --volume "$next:/next:ro" --env SHIELD_NEXT_DIST=/next
fi
case " $methods " in
  *" brew "*) set -- "$@" --env SHIELD_BREW=/home/linuxbrew/.linuxbrew/bin/brew ;;
esac

exec docker run "$@" "$image" sh -c "$setup /src/packaging/test-installs.sh /dist $methods"
