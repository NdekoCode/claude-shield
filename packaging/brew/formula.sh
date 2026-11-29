#!/bin/sh
# Usage: packaging/brew/formula.sh <version> <base-url> <checksums.txt>
# Prints the Homebrew formula of one release. <base-url> is the folder that holds the archives:
# https://github.com/NdekoCode/claude-shield/releases/download/v<version> for a release, or a
# file:// folder for a rehearsal on this machine.
set -eu

version="$1"
base="$2"
sums="$3"

# The sum of claude-shield-<target>.tar.gz; empty when checksums.txt does not list it.
sum_of() {
  awk -v name="claude-shield-$1.tar.gz" '$2 == name { print $1 }' "$sums"
}

mac_arm="$(sum_of aarch64-apple-darwin)"
mac_intel="$(sum_of x86_64-apple-darwin)"
linux_arm="$(sum_of aarch64-unknown-linux-musl)"
linux_intel="$(sum_of x86_64-unknown-linux-musl)"
for found in "$mac_arm" "$mac_intel" "$linux_arm" "$linux_intel"; do
  if [ -z "$found" ]; then
    echo "formula.sh: $sums lacks one of the four archives." >&2
    exit 1
  fi
done

# The formula always names its version. Homebrew reads "64-apple-darwin" and
# "64-unknown-linux-musl" from the x86_64 archive URLs, even under .../v1.2.3/, so without this
# line an Intel install lands under that name and never upgrades. `brew audit --strict` calls the
# line redundant on Apple silicon, where the URL does give the version; taps are not audited.
cat <<FORMULA
class ClaudeShield < Formula
  desc "Token-saving guardrails and multi-session runs for Claude Code"
  homepage "https://github.com/NdekoCode/claude-shield"
  # Homebrew reads "64-apple-darwin" from the x86_64 archive names, so the version is named here.
  version "$version"
  license "MIT"

  on_macos do
    on_arm do
      url "$base/claude-shield-aarch64-apple-darwin.tar.gz"
      sha256 "$mac_arm"
    end
    on_intel do
      url "$base/claude-shield-x86_64-apple-darwin.tar.gz"
      sha256 "$mac_intel"
    end
  end

  on_linux do
    on_arm do
      url "$base/claude-shield-aarch64-unknown-linux-musl.tar.gz"
      sha256 "$linux_arm"
    end
    on_intel do
      url "$base/claude-shield-x86_64-unknown-linux-musl.tar.gz"
      sha256 "$linux_intel"
    end
  end

  def install
    bin.install "claude-shield"
  end

  def caveats
    <<~EOS
      To add the hooks, skills and agents to Claude Code, run:
        claude-shield install
      Run it again after each \`brew upgrade claude-shield\`.
    EOS
  end

  test do
    assert_match "claude-shield #{version}", shell_output("#{bin}/claude-shield --version")
  end
end
FORMULA
