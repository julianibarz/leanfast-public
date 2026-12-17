#!/usr/bin/env bash
# The first workspace and snapshot, as lts: deploy-kit/hetzner/install.sh `toolchain` (the open-math-agents clone) and
# `bootstrap`, without sudo (we are lts) and without the parts that need root (/srv/lts/oma.git and /srv/lts/state are
# made lts's by the image). Idempotent: every step checks before it changes. Run at image build and by start.sh.
set -euo pipefail
S=/srv/lts/state B=$S/fcmain.base TC=/mnt/oma/elan/toolchains/leanprover--lean4---v4.33.1
log() { echo "[lts-bootstrap $(date -u +%T)Z] $*" >&2; }
[ "$(id -un)" = lts ] || { log "run as lts"; exit 1; }
export ELAN_HOME=/mnt/oma/elan PATH=/mnt/oma/elan/bin:$PATH HOME=${HOME:-/home/lts}
[ -x $TC/bin/lean ] && [ -d /mnt/oma/fc/.lake/build ] || { log "no toolchain in /mnt/oma (image build incomplete)"; exit 1; }
[ "$(tr -d '[:space:]' < /srv/lts/fc_rev)" = "$(git -C /mnt/oma/fc rev-parse HEAD)" ] || { log "/mnt/oma/fc is not at /srv/lts/fc_rev"; exit 1; }

# open-math-agents (install.sh toolchain clones it blob-less, with every commit's trees): here every commit but NO trees
# (--filter=tree:0: minutes; a blob-less clone of all history is far too slow for GitHub to serve: 346k commits of
# 85k-file trees), then blob-less from now on: each later fetch (lts-fcsync) brings its new commits with their trees, as
# on the VM. The tip's trees come from a depth-1 clone's pack. Commits from before the clone have no trees: lts-check
# never needs them (an older oma_commit is an ancestor of the snapshot: commits only); `lts-prebuild all` would (its
# git log): start.sh warms up through `lts-prebuild queued` instead.
OMA_URL=https://github.com/lefttosolve2/open-math-agents
if [ ! -f /srv/lts/oma.git/HEAD ]; then
  t=$(mktemp -d /srv/lts/state/.omaclone.XXXXXX)
  log "cloning $OMA_URL (all commits, no trees yet)"
  timeout -k 10 "${LTS_OMA_CLONE_TIMEOUT_S:-1800}" git clone -q --bare --filter=tree:0 "$OMA_URL" "$t/oma.git" ||
    { log "clone failed"; rm -rf "$t"; exit 1; }
  git -C "$t/oma.git" config remote.origin.fetch '+refs/heads/main:refs/heads/main'
  git -C "$t/oma.git" config remote.origin.partialclonefilter blob:none
  timeout -k 10 600 git clone -q --bare --filter=blob:none --depth 1 "$OMA_URL" "$t/tip.git" || { log "tip clone failed"; rm -rf "$t"; exit 1; }
  cp "$t/tip.git"/objects/pack/* "$t/oma.git/objects/pack/"
  timeout -k 10 600 git -C "$t/oma.git" fetch -q origin || { log "fetch failed"; rm -rf "$t"; exit 1; }
  GIT_NO_LAZY_FETCH=1 git -C "$t/oma.git" ls-tree refs/heads/main -- tools data statements reductions proofs >/dev/null ||
    { log "main's trees are missing after the clone"; rm -rf "$t"; exit 1; }
  # (/srv/lts/oma.git is an empty dir of lts's in root's /srv/lts: filled, not replaced)
  (shopt -s dotglob; mv "$t/oma.git"/* /srv/lts/oma.git/); rm -rf "$t"
fi
# A snapshot is `git archive` of main's tools/ data/ statements/ reductions/ (~90k files): in a blob-less repo,
# git archive would fetch them one by one. A sparse checkout fetches the missing ones in one batch first (then goes;
# the blobs stay). Also on a start from an image whose snapshot is weeks old: main is fetched first, so the batch
# holds everything added since.
if [ -L $S/fcmain ]; then
  timeout -k 10 600 git -c core.hooksPath=/dev/null -C /srv/lts/oma.git fetch -q origin || log "fetch of main failed: the image's snapshot serves until lts-fcsync catches up"
fi
if :; then
  W=$S/.omaprefetch; rm -rf "$W"; git -C /srv/lts/oma.git worktree prune
  log "prefetching main's tools/ data/ statements/ reductions/ blobs (one batch)"
  if git -C /srv/lts/oma.git worktree add -q --no-checkout --detach "$W" refs/heads/main &&
     git -C "$W" sparse-checkout set --no-cone tools data statements reductions &&
     timeout -k 10 1200 git -c core.hooksPath=/dev/null -C "$W" checkout -q --detach refs/heads/main; then :
  else log "prefetch failed (lts-fcsync fetches what is missing one by one)"; fi
  rm -rf "$W"; git -C /srv/lts/oma.git worktree prune
fi

if [ -L $S/fcmain ] || [ -d $B/.lake ]; then log "workspace exists already ($(readlink $S/fcmain || echo $B))"
else
  log "first workspace $B: formal-conjectures at $(cat /srv/lts/fc_rev) + the merged libraries' lean_lib entries"
  rm -rf $B.new; install -d -m 755 $B.new
  cd /mnt/oma/fc
  # sources and root files (not .git, not .lake), copies: the base must be lts's (Lake writes beside them)
  tar --exclude=./.git --exclude=./.lake -cf - . | tar -xf - -C $B.new
  mkdir -p $B.new/.lake $B.new/OMAStatements $B.new/OMAReductions
  # FC's own build copied; the packages (Mathlib etc.) shared read-only
  cp -a /mnt/oma/fc/.lake/build $B.new/.lake/build
  ln -s /mnt/oma/fc/.lake/packages $B.new/.lake/packages
  for e in /mnt/oma/fc/.lake/*; do n=${e##*/}; case $n in build|packages) ;; *) cp -a "$e" $B.new/.lake/;; esac; done
  # (copies of root's read-only files: lts's own now, writable as on the VM, where sudo -u lts cp -a made them lts's)
  chmod -R u+w $B.new
  cd $B.new
  python3 -I - <<'PY'
text = open("lakefile.toml", encoding="utf-8").read()
opts = "leanOptions = { autoImplicit = true, relaxedAutoImplicit = true }"
for lib in ("OMAReductions", "OMAStatements"):
    if 'name = "%s"' % lib not in text:
        text += '\n[[lean_lib]]\nname = "%s"\nglobs = ["%s.+"]\n%s\n' % (lib, lib, opts)
open("lakefile.toml", "w", encoding="utf-8").write(text)
PY
  grep -c 'name = "OMA' lakefile.toml >/dev/null
  cd /; mv -T $B.new $B
fi
install -d -m 755 $S/snap
log "snapshot of main (lts-fcsync)"
# (bounded: with a snapshot from the image the gateway starts anyway and the 2-minute lts-fcsync loop catches up)
timeout -k 10 "${LTS_BOOT_SYNC_TIMEOUT_S:-900}" /srv/lts/bin/lts-fcsync || log "lts-fcsync failed or timed out (exit $?)"
[ -L $S/fcmain ] && log "fcmain -> $(readlink $S/fcmain)" || { log "no snapshot made"; exit 1; }
