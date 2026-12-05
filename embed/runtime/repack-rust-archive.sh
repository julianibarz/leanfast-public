#!/bin/bash
# Repacks a runtime archive that carries a Rust staticlib so that it links into a Rust binary built
# with LTO (host/ leanfastd: lto = "thin"). As shipped, the staticlib's copy of std sits in the plain
# part of embed/build.rs's split; the binary's own std, LTO'd, keeps some of its symbols global and
# internalizes others, so a std member gets pulled from the archive and clashes (duplicate
# alloc::raw_vec::handle_error, ...). Here every member that is not stock-named is prelinked into one
# object (ld.lld -r) and every symbol it defines is made local except the runtime's C/C++ interface:
# the names in KEEP (one per line; '#' and '@' lines ignored, e.g. the archive's replaced.txt) and
# every lean_* / lean::* it defines. The binary's std and the runtime's never meet.
#   repack-rust-archive.sh ARCHIVE KEEP OUT.a        Needs LEAN_SYSROOT, llvm-objcopy and nm.
set -euo pipefail
T=${LEAN_SYSROOT:?set LEAN_SYSROOT}
A=$(cd "$(dirname "$1")" && pwd)/$(basename "$1"); K=$(cd "$(dirname "$2")" && pwd)/$(basename "$2")
O=$(cd "$(dirname "$3")" && pwd)/$(basename "$3")
command -v llvm-objcopy >/dev/null || { echo "llvm-objcopy not found" >&2; exit 1; }
W=$(mktemp -d); trap 'rm -rf "$W"' EXIT
mkdir "$W/x"
"$T/bin/llvm-ar" t "$T/lib/lean/libleanrt.a" | sort > "$W/stock"
"$T/bin/llvm-ar" t "$A" > "$W/all"
[ "$(sort "$W/all" | uniq -d | wc -l)" = 0 ] || { echo "$A: a member name occurs twice" >&2; exit 1; }
grep -Fxf "$W/stock" "$W/all" > "$W/stocknamed" || true
grep -vFxf "$W/stock" "$W/all" > "$W/extra" || { echo "$A: no member beyond the stock ones; nothing to repack" >&2; exit 1; }
(cd "$W/x" && "$T/bin/llvm-ar" x "$A")
(cd "$W/x" && "$T/bin/ld.lld" -r -o "$W/rust.o" $(cat "$W/extra"))
nm --defined-only -g "$W/rust.o" | awk '{print $3}' | sort -u > "$W/defined"
{ grep -v '^[#@]' "$K" | grep . || true; grep -E '^(lean_|_ZN4lean)' "$W/defined" || true; } | sort -u \
  | comm -12 - "$W/defined" > "$W/keep"
llvm-objcopy --keep-global-symbols="$W/keep" "$W/rust.o" "$W/x/leanrt-rust.o"
rm -f "$O"
(cd "$W/x" && "$T/bin/llvm-ar" rcs "$O" $(cat "$W/stocknamed") leanrt-rust.o)
echo "$(wc -l < "$W/stocknamed") stock-named members + leanrt-rust.o ($(wc -l < "$W/extra") members prelinked; $(wc -l < "$W/keep") of $(wc -l < "$W/defined") global symbols kept)"
sha256sum "$O"
