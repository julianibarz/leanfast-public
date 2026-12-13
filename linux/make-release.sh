#!/bin/bash
# Builds a release of leanfast for Linux x86_64 and lays it out as OUTDIR/VERSION/:
#
#   linux/make-release.sh VERSION OUTDIR [--speedup X] [--verdicts N:MISMATCHES] [--notes TEXT]
#                         [--release-json FILE]
#
# OUTDIR/VERSION/ is read-only when done and relocatable: nothing in it names the build machine, its
# own place or the machine it will run on. What differs per machine (the toolchain's place, the
# configuration, the state directory) is in ~/.config/leanfast/VERSION/, written there by its
# install.sh. It needs the Lean toolchain it was built against, and python3 only for tools/lfprof.py.
# See linux/release/INSTALL.md. Beside OUTDIR (default: OUTDIR/../release.json) it writes the
# release.json of the swarm's protocol, pointing at this version; --speedup, --verdicts and --notes
# fill in its measured fields (null otherwise). The per-file manifest is OUTDIR/VERSION/manifest.json.
#
#   LEAN_SYSROOT      toolchain to build against (default: elan's leanprover--lean4---v4.33.1)
#   LF_RELEASE_BUILD  build directory, kept between releases so that unchanged objects are not
#                     compiled again (default: OUTDIR/.build)
#   LF_NATIVE         default 0 here: code for any x86-64 processor, not only the build machine's
#   LF_STATIC_LEAN=1  link Lean's archives into bin/leanfastd, with a patched runtime in place of
#                     libleanrt.a: LF_LEANRT_DIR=DIR, a directory with libleanrt.a, SHA256SUMS (which
#                     must list it) and BUILD.txt or README.txt: by default bin/rc-p7-once-nat-kc5-reclaim11
#                     (the Rust runtime of p7-once plus kcache v5 and tag reclaim, and the interpreter
#                     cancel fix in its libleancpp.a; its `features` file says which), else LF_LEANRT_DIR=bin/refs-free-tasks-p7-once (without kcache and
#                     reclaim), bin/refs-free-tasks-p6 (without once-defer) or bin/leanrt-p6 (the C++
#                     patch-6 runtime); or LF_LEANRT_ARCHIVE=FILE, unchecked.
#                     manifest.json and release.json record the runtime's name, the archive's sha256,
#                     the first line of BUILD.txt (else README.txt) and its features. libleancpp.a is the
#                     runtime directory's own when its SHA256SUMS lists one (checked; the reclaim runtime's
#                     carries lean_lf_reclaim_safe_v1, without which the engine leaves tag reclaim off),
#                     else the toolchain's, unless LF_LEANCPP_ARCHIVE names another (native/libleancpp.a
#                     there adds the native interpreter, which a release leaves off; manifest.json
#                     "leancpp" and "features" say so).
#                     Without LF_STATIC_LEAN: dynamic, libleanshared from toolchain/lib/lean
#   LF_ALLOW_DIRTY=1  build although tracked files differ from the commit (manifest.json says so)
#   LF_SYSTEM_GLIBC=1 link the Rust parts against this machine's C library; by default they are linked
#                     with the toolchain's clang against the old glibc it ships (as Lean itself is), so
#                     that the release runs wherever libleanshared does
#   LF_REUSE_BINARIES=DIR  build nothing: take bin/leanfast and libexec/leanfastd, byte for byte, from the
#                     release DIR of the same VERSION (checked against its SHA256SUMS), with its link mode
#                     and runtime archive, and package them with this commit's scripts, template and
#                     documents. manifest.json then names the commit the binaries were built from.
#   LF_KERNEL_CACHE=1 turn on the kernel-accept cache and decide in parallel (LEANFAST_DECL_CACHE,
#                     LEANFAST_DECIDE_PAR; docs/decide-par.md) in etc/release.env
#   LF_JOBS, LF_CARGO as for linux/build-server.sh
set -euo pipefail
usage() { echo "usage: $0 VERSION OUTDIR [--speedup X] [--verdicts N:MISMATCHES] [--notes TEXT] [--release-json FILE]" >&2; exit 64; }
[ $# -ge 2 ] || usage
VERSION=$1
OUTARG=$2
shift 2
SPEEDUP= VERDICTS= NOTES= TOP=
while [ $# -gt 0 ]; do
  case "$1" in
    --speedup) SPEEDUP=${2:?}; shift 2;;
    --verdicts) VERDICTS=${2:?}; shift 2;;
    --notes) NOTES=${2:?}; shift 2;;
    --release-json) TOP=${2:?}; shift 2;;
    *) usage;;
  esac
done
[[ $VERSION =~ ^[0-9A-Za-z][0-9A-Za-z._+-]*$ ]] || { echo "bad version: $VERSION" >&2; exit 64; }
mkdir -p "$OUTARG"
OUT=$(cd "$OUTARG" && pwd)
TOP=${TOP:-$(dirname "$OUT")/release.json}
SRC=$(cd "$(dirname "$0")/.." && pwd)
T=${LEAN_SYSROOT:-$HOME/.elan/toolchains/leanprover--lean4---v4.33.1}
T=$(cd "$T" && pwd)
D=$OUT/$VERSION
[ -e "$D" ] && { echo "$D exists already" >&2; exit 1; }
COMMIT=$(git -C "$SRC" rev-parse HEAD)
DIRTY=$(git -C "$SRC" status --porcelain --untracked-files=no | wc -l)
if [ "$DIRTY" != 0 ] && [ "${LF_ALLOW_DIRTY:-0}" != 1 ]; then
  echo "tracked files differ from $COMMIT (LF_ALLOW_DIRTY=1 builds anyway):" >&2
  git -C "$SRC" status --short --untracked-files=no >&2
  exit 1
fi

REUSE=${LF_REUSE_BINARIES:-}
if [ -n "$REUSE" ]; then
  REUSE=$(cd "$REUSE" && pwd)
  [ "$(cat "$REUSE/VERSION")" = "$VERSION" ] || { echo "$REUSE is version $(cat "$REUSE/VERSION"), not $VERSION" >&2; exit 1; }
  (cd "$REUSE" && grep -E '  (bin/leanfast|libexec/leanfastd)$' SHA256SUMS | sha256sum --quiet -c) ||
    { echo "the binaries in $REUSE do not match its SHA256SUMS" >&2; exit 1; }
  LINK=$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["link_mode"])' "$REUSE/manifest.json")
  RT_ARCHIVE=
  [ $LINK = static ] || export LF_RPATH='$ORIGIN/../toolchain/lib/lean'
elif [ "${LF_STATIC_LEAN:-0}" = 1 ]; then
  grep -q LF_STATIC_LEAN "$SRC/linux/build-server.sh" || { echo "this build-server.sh cannot link libleanshared in" >&2; exit 1; }
  LINK=static
  export LF_STATIC_LEAN=1
  # With the toolchain's own libleanrt.a, embed/shim/lf_taskhook.c's in-memory patch (made for
  # libleanshared) crashes the static server at start unless LF_TASK_HOOK=0.
  RT_DIR=${LF_LEANRT_DIR:-}
  if [ -z "$RT_DIR" ] && [ -z "${LF_LEANRT_ARCHIVE:-}" ] && [ -d "$SRC/bin/rc-p7-once-nat-kc5-reclaim11" ]; then RT_DIR=$SRC/bin/rc-p7-once-nat-kc5-reclaim11; fi
  if [ -n "$RT_DIR" ]; then
    RT_DIR=$(cd "$RT_DIR" && pwd)
    [ -f "$RT_DIR/libleanrt.a" ] && [ -f "$RT_DIR/SHA256SUMS" ] || { echo "$RT_DIR needs libleanrt.a and SHA256SUMS" >&2; exit 1; }
    want=$(awk '$2 ~ /(^|\/)libleanrt\.a$/ { print $1; exit }' "$RT_DIR/SHA256SUMS")
    have=$(sha256sum "$RT_DIR/libleanrt.a" | cut -d' ' -f1)
    [ -n "$want" ] && [ "$want" = "$have" ] || { echo "$RT_DIR/libleanrt.a ($have) does not match its SHA256SUMS (${want:-no entry})" >&2; exit 1; }
    export LF_LEANRT_ARCHIVE="$RT_DIR/libleanrt.a"
    want=$(awk '$2 == "libleancpp.a" { print $1; exit }' "$RT_DIR/SHA256SUMS")
    if [ -n "$want" ] && [ -z "${LF_LEANCPP_ARCHIVE:-}" ]; then
      have=$(sha256sum "$RT_DIR/libleancpp.a" | cut -d' ' -f1)
      [ "$want" = "$have" ] || { echo "$RT_DIR/libleancpp.a ($have) does not match its SHA256SUMS ($want)" >&2; exit 1; }
      export LF_LEANCPP_ARCHIVE="$RT_DIR/libleancpp.a"
    fi
  fi
  [ -n "${LF_LEANRT_ARCHIVE:-}" ] || { echo "LF_STATIC_LEAN=1 needs LF_LEANRT_ARCHIVE (the patched runtime)" >&2; exit 1; }
  RT_ARCHIVE=$LF_LEANRT_ARCHIVE
  [ -f "$RT_ARCHIVE" ] || { echo "no runtime archive $RT_ARCHIVE" >&2; exit 1; }
  unset LF_RPATH
else
  LINK=dynamic
  RT_ARCHIVE=
  # Resolved by the loader against the directory of the binary itself, wherever the release is.
  export LF_RPATH='$ORIGIN/../toolchain/lib/lean'
fi

if [ -n "$REUSE" ]; then
  B=$(mktemp -d)
  mkdir -p "$B/bin"
  cp "$REUSE/bin/leanfast" "$B/bin/leanfast"
  cp "$REUSE/libexec/leanfastd" "$B/bin/leanfastd"
else
B=${LF_RELEASE_BUILD:-$OUT/.build}
mkdir -p "$B"
B=$(cd "$B" && pwd)
export LF_RELEASE_VERSION=$VERSION LF_GIT_COMMIT=$COMMIT
if [ "${LF_SYSTEM_GLIBC:-0}" != 1 ]; then
  # Rust's std asks for libutil and libgcc, which the toolchain's sysroot lacks: an empty archive and
  # the system compiler's static libgcc (no C library version in it) stand in.
  mkdir -p "$B/stub"
  rm -f "$B/stub/libutil.a"
  ar rcs "$B/stub/libutil.a"
  ln -sfn "$(gcc -print-libgcc-file-name)" "$B/stub/libgcc.a"
  export RUSTFLAGS="-C linker=$T/bin/clang -C link-arg=--sysroot=$T -C link-arg=-fuse-ld=lld -C link-arg=-L$T/lib \
-C link-arg=-L$T/lib/glibc -C link-arg=-L$B/stub -C link-arg=-lc_nonshared -C link-arg=-lpthread_nonshared"
fi
LF_ROOT=$B LF_TARGET_DIR=$B/target LF_NATIVE=${LF_NATIVE:-0} LEAN_SYSROOT=$T bash "$SRC/linux/build-server.sh"
fi

S=$OUT/.stage-$VERSION
rm -rf "$S"
mkdir -p "$S/bin" "$S/etc" "$S/libexec" "$S/tools" "$S/selftest"
echo "$VERSION" > "$S/VERSION"
install -m 755 "$B/bin/leanfast" "$S/bin/"
install -m 755 "$B/bin/leanfastd" "$S/libexec/"
# The drop-in: the client takes nothing from the name it is started under, and a link costs no exec.
ln -s leanfast "$S/bin/lean"
if [ $LINK = dynamic ]; then
  rp=$(readelf -d "$S/libexec/leanfastd" | sed -n 's/.*(RUNPATH).*\[\(.*\)\]/\1/p')
  [ "$rp" = "$LF_RPATH" ] || { echo "libexec/leanfastd has run path '$rp', not '$LF_RPATH'" >&2; exit 1; }
fi
for f in leanfastd leanfastd-run; do install -m 755 "$SRC/linux/release/$f" "$S/bin/"; done
install -m 755 "$SRC/linux/release/cadical" "$SRC/mac/leanfastd-run.sh" "$S/libexec/"
install -m 755 "$SRC/linux/release/install.sh" "$SRC/linux/release/selftest.sh" "$S/"
install -m 755 "$SRC/linux/lfprof.py" "$S/tools/"
GITHASH=$("$T/bin/lean" --githash)
LEANV=$("$T/bin/lean" --version | sed -n 's/^Lean (version \([0-9.]*\),.*/\1/p')
TOOLCHAIN_ID="lean-$LEANV-${GITHASH:0:8}"
python3 "$SRC/linux/release/template.py" "$SRC/linux/leanfast.linux.json" "$TOOLCHAIN_ID" > "$S/etc/leanfast.json.template"
sha256sum "$T/lib/lean/libleanshared.so" | cut -d' ' -f1 > "$S/etc/toolchain.sha256"
# The engine's switches the release turns on (bin/leanfastd-run reads them before the machine's own env,
# which can set any of them to 0): LF_KERNEL_CACHE=1, the kernel-accept cache and decide in parallel.
{
  echo "# Switches of this release's engine (written by linux/make-release.sh)."
  if [ "${LF_KERNEL_CACHE:-0}" = 1 ]; then echo "export LEANFAST_DECL_CACHE=1"; echo "export LEANFAST_DECIDE_PAR=1"; fi
} > "$S/etc/release.env"
# Expected answers, from stock Lean on this machine, each run in a directory of its own.
for f in "$SRC"/linux/release/selftest/*.lean; do
  n=$(basename "$f" .lean)
  w=$(mktemp -d)
  cp "$f" "$w/"
  set +e
  (cd "$w" && "$T/bin/lean" "$n.lean" > "$S/selftest/$n.expected" 2>/dev/null)
  echo $? > "$S/selftest/$n.code"
  set -e
  rm -rf "$w"
  cp "$f" "$S/selftest/"
done
sed "s/@VERSION@/$VERSION/g" "$SRC/linux/release/INSTALL.md" > "$S/INSTALL.md"
(cd "$S" && find . -type f ! -name SHA256SUMS ! -name manifest.json | sed 's|^\./||' | sort | xargs sha256sum > SHA256SUMS)
python3 "$SRC/linux/release/manifest.py" "$S" --version "$VERSION" --commit "$COMMIT" --dirty "$DIRTY" \
  --link "$LINK" --toolchain "$T" --toolchain-id "$TOOLCHAIN_ID" --githash "$GITHASH" \
  --proto "$SRC/rust/lf-core/src/proto.rs" --native "${LF_NATIVE:-0}" \
  --runtime-archive "$RT_ARCHIVE" --runtime-patched "${LF_LEANRT_ARCHIVE:+1}" --runtime-dir "${RT_DIR:-}" \
  --leancpp "${LF_LEANCPP_ARCHIVE:-}" --reuse "$REUSE" > "$S/manifest.json"
[ -z "$REUSE" ] || rm -rf "$B"
mv "$S" "$D"
chmod -R a-w "$D"
python3 "$SRC/linux/release/manifest.py" --top "$D" --lean "v$LEANV" --speedup "$SPEEDUP" --verdicts "$VERDICTS" \
  --notes "$NOTES" > "$TOP.tmp.$$"
mv -f "$TOP.tmp.$$" "$TOP"
note=""; [ "$DIRTY" != 0 ] && note=", $DIRTY tracked files changed"
echo "release $VERSION ($LINK, commit ${COMMIT:0:12}$note) in $D; $TOP points at it"
