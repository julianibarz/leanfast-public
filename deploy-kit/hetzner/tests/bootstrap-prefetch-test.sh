#!/usr/bin/env bash
# Local file:// partial clones only; no root, network, Lean installation or GNU userland required.
set -euo pipefail
TEST_DIR=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
scratch=$(mktemp -d "$TEST_DIR/.bootstrap-prefetch.XXXXXX")
trap 'rm -rf "$scratch"' EXIT
export TMPDIR=$scratch GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
export GIT_AUTHOR_NAME=Test GIT_AUTHOR_EMAIL=test@example.invalid
export GIT_COMMITTER_NAME=$GIT_AUTHOR_NAME GIT_COMMITTER_EMAIL=$GIT_AUTHOR_EMAIL
mkdir -p "$scratch/bin"
fail() { echo "FAIL: $*" >&2; exit 1; }
git --version >/dev/null || fail "a working Git with partial-clone and sparse-checkout support is required"

# macOS has no timeout by default. Keep the installer's real Git commands, with a local timeout shim.
if ! command -v timeout >/dev/null 2>&1; then
  cat > "$scratch/bin/timeout" <<'PY'
#!/usr/bin/env python3
import subprocess
import sys
try:
    sys.exit(subprocess.run(sys.argv[4:], timeout=float(sys.argv[3])).returncode)
except subprocess.TimeoutExpired:
    sys.exit(124)
PY
  chmod +x "$scratch/bin/timeout"
fi
export PATH=$scratch/bin:$PATH
export LTS_ROOT=$scratch/lts LTS_STATE_DIR=$scratch/lts/state OMA_ROOT=$scratch/oma
export TC=$scratch/toolchain OMA_URL=file://$scratch/origin.git
export TEST_SCRATCH=$scratch
source "$TEST_DIR/../install.sh"
mkdir -p "$LTS_STATE_DIR" "$LTS_ROOT/oma.git" "$scratch/source"
git -C "$scratch/source" init -q
git -C "$scratch/source" checkout -qb main
mkdir -p "$scratch/source/history-only"
echo old > "$scratch/source/history-only/old.txt"
git -C "$scratch/source" add .
git -C "$scratch/source" commit -qm old
old_tree=$(git -C "$scratch/source" rev-parse HEAD:history-only)
echo new > "$scratch/source/history-only/old.txt"
for dir in tools data statements reductions proofs; do
  mkdir -p "$scratch/source/$dir"
  printf '%s source\n' "$dir" > "$scratch/source/$dir/file.txt"
done
git -C "$scratch/source" add -A
git -C "$scratch/source" commit -qm tip
git clone -q --bare "$scratch/source" "$scratch/origin.git"
git -C "$scratch/origin.git" config uploadpack.allowFilter true
git -C "$scratch/origin.git" config uploadpack.allowAnySHA1InWant true
for dir in tools data statements reductions; do
  git -C "$scratch/source" rev-parse "HEAD:$dir/file.txt"
done | sort > "$scratch/wanted"
proof_blob=$(git -C "$scratch/source" rev-parse HEAD:proofs/file.txt)
objects() { git -C "$LTS_ROOT/oma.git" cat-file --batch-all-objects --batch-check='%(objectname)' 2>/dev/null | sort; }

oma_clone "$LTS_ROOT/oma.git" "$LTS_STATE_DIR" "$OMA_URL"
[ "$(git -C "$LTS_ROOT/oma.git" rev-parse --is-bare-repository)" = true ] || fail "clone is not bare"
[ "$(git -C "$LTS_ROOT/oma.git" rev-list --count main)" = 2 ] || fail "full commit history missing"
[ ! -f "$LTS_ROOT/oma.git/shallow" ] || fail "main clone became shallow"
[ "$(git -C "$LTS_ROOT/oma.git" config remote.origin.partialclonefilter)" = blob:none ] || fail "wrong ongoing filter"
[ "$(git -C "$LTS_ROOT/oma.git" config remote.origin.fetch)" = '+refs/heads/main:refs/heads/main' ] || fail "wrong refspec"
objects > "$scratch/before"
grep -qxF "$old_tree" "$scratch/before" || fail "historical trees missing (lts-prebuild all needs them)"
[ -z "$(comm -12 "$scratch/wanted" "$scratch/before")" ] || fail "clone fetched source blobs"
# Check every tip subtree is present.
for dir in tools data statements reductions proofs; do
  tree=$(git -C "$scratch/source" rev-parse "HEAD:$dir")
  grep -qxF "$tree" "$scratch/before" || fail "tip tree missing: $dir"
done
echo 'ok: bare clone has full history with its trees, no blobs, and blob:none filter'

# Seed the unrelated FC/toolchain inputs. Reusing a base also avoids the existing Linux-only mv -T.
mkdir -p "$OMA_ROOT/fc/.lake/build" "$LTS_STATE_DIR/fcmain.base/.lake" "$TC/bin" "$LTS_ROOT/bin"
touch "$TC/bin/lean"; chmod +x "$TC/bin/lean"
git -C "$OMA_ROOT/fc" init -q
git -C "$OMA_ROOT/fc" commit -qm fc --allow-empty
git -C "$OMA_ROOT/fc" rev-parse HEAD > "$LTS_ROOT/fc_rev"

# Simulate privilege switching and directory ownership only; all Git operations remain real.
sudo() {
  [ "$1 $2 $3" = '-u lts -H' ] || fail "expected all bootstrap commands to run as lts"
  shift 3
  "$@"
}
install() {
  [ "$1 $2 $3 $4 $5 $6 $7" = '-d -o lts -g lts -m 755' ] || fail "unexpected install arguments"
  shift 7
  mkdir -p "$@"
}
cat > "$LTS_ROOT/bin/lts-fcsync" <<'SH'
#!/usr/bin/env bash
set -euo pipefail
[ ! -L "$LTS_STATE_DIR/fcmain" ] || exit 0
git -C "$LTS_ROOT/oma.git" cat-file --batch-all-objects --batch-check='%(objectname)' 2>/dev/null | sort > "$TEST_SCRATCH/at-sync"
[ -z "$(comm -23 "$TEST_SCRATCH/wanted" "$TEST_SCRATCH/at-sync")" ] || { echo 'FAIL: fcsync ran before batch prefetch' >&2; exit 1; }
git -C "$LTS_ROOT/oma.git" archive main tools data statements reductions > /dev/null
ln -s fcmain.base "$LTS_STATE_DIR/fcmain"
echo snapshot > "$TEST_SCRATCH/synced"
SH
chmod +x "$LTS_ROOT/bin/lts-fcsync"
bootstrap
[ -f "$scratch/synced" ] || fail "fcsync was not called"
objects > "$scratch/after"
[ -z "$(comm -23 "$scratch/wanted" "$scratch/after")" ] || fail "selected blobs missing"
# (checked at the lts-fcsync call, i.e. right after the prefetch: git archive itself may fetch a few more)
! grep -qxF "$proof_blob" "$scratch/at-sync" || fail "sparse prefetch fetched proofs"
assert_clean() {
  [ "$(git -C "$LTS_ROOT/oma.git" worktree list --porcelain | count_worktrees)" = 1 ] || fail "temporary worktree registration remains"
  [ -z "$(find "$LTS_STATE_DIR" -name '.omaprefetch.*' -o -name '.omaclone.*')" ] || fail "temporary directory remains"
}
count_worktrees() { awk '/^worktree / { n++ } END { print n+0 }'; }
assert_clean
echo 'ok: bootstrap batch-prefetches selected blobs before fcsync and removes its worktree'

export GIT_TRACE=$scratch/rerun.trace
oma_clone "$LTS_ROOT/oma.git" "$LTS_STATE_DIR" "$OMA_URL"
bootstrap
unset GIT_TRACE
objects > "$scratch/rerun"
cmp "$scratch/after" "$scratch/rerun" || fail "rerun changed object store"
! grep -Eq 'built-in: git (clone|fetch|worktree|checkout|sparse-checkout)' "$scratch/rerun.trace" || fail "rerun did Git setup work"
assert_clean
echo 'ok: rerun skips clone and prefetch'

# Fail sparse setup after worktree registration; cleanup and the warning must survive.
rm "$LTS_STATE_DIR/fcmain"
git() {
  if [ "$1" = -C ] && [ "$3" = sparse-checkout ]; then return 1; fi
  command git "$@"
}
oma_prefetch "$LTS_ROOT/oma.git" "$LTS_STATE_DIR" > "$scratch/failure.log" 2>&1
unset -f git
grep -q 'prefetch failed' "$scratch/failure.log" || fail "prefetch failure was not logged"
assert_clean
echo 'ok: failed prefetch only logs a warning and cleans up'
echo 'PASS: bootstrap prefetch regression test'
