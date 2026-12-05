#!/bin/sh
# Puts the pinned nano-lean source plus our patch at kernel/third_party/nano-lean.
# Usage: prepare-nano-lean.sh [PATH_TO_NANO_LEAN_GIT_CHECKOUT]
set -eu
PIN=a9f57bb98ef52713ff24a248c50189de0faa8502
SRC=${1:-/home/claude/third_party/nano-lean}
HERE=$(cd "$(dirname "$0")/.." && pwd)
DST=$HERE/third_party/nano-lean
git -C "$SRC" cat-file -e "$PIN^{commit}"
mkdir -p "$HERE/third_party"
TMP=$(mktemp -d "$HERE/third_party/.nano-lean.XXXXXX")
git -C "$SRC" archive "$PIN" | tar -x -C "$TMP"
patch -s -p1 -d "$TMP" < "$HERE/patches/nano-lean-layered-store.patch"
if [ -e "$DST" ]; then mv "$DST" "$TMP.old"; fi
mv "$TMP" "$DST"
echo "nano-lean $PIN + layered-store patch at $DST"
