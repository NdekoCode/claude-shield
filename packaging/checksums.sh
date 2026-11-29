#!/bin/sh
# Usage: packaging/checksums.sh <dir>
# Writes <dir>/checksums.txt: the SHA-256 sum of each .tar.gz in <dir>, in the format
# `shasum -c` and `sha256sum -c` read back.
set -eu

cd "$1"
if command -v sha256sum >/dev/null 2>&1; then
  sha256sum -- *.tar.gz > checksums.txt
else
  shasum -a 256 -- *.tar.gz > checksums.txt
fi
cat checksums.txt
