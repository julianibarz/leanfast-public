#!/bin/bash
# bash tests/sandbox-wrapper-test.sh [--real]: rootfs/opt/lts-space/sandbox/bwrap.
#   default: argument rewriting against a fake bwrap (any OS)
#   --real (Linux with working bubblewrap): /srv/lts/api is empty inside, and a read-only bind mount point cannot be
#            renamed away from inside a sandbox (store/crash, store/commands)
set -u; H=$(cd "$(dirname "$0")/.." && pwd); W=$H/rootfs/opt/lts-space/sandbox/bwrap
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT; fail=0
ok() { if [ "$2" = "$3" ]; then echo "ok   $1"; else echo "FAIL $1"; echo "     want: $2"; echo "     got:  $3"; fail=1; fi; }
printf '#!/bin/bash\nprintf "%%s|" "$@"\n' > "$T/fake"; chmod +x "$T/fake"
r=$(LTS_REAL_BWRAP=$T/fake "$W" --unshare-all --die-with-parent --ro-bind / / --ro-bind /dev/null /k --tmpfs /tmp env -i lake build)
ok "mask right after the root bind" "--unshare-all|--die-with-parent|--ro-bind|/|/|--tmpfs|/srv/lts/api|--ro-bind|/dev/null|/k|--tmpfs|/tmp|env|-i|lake|build|" "$r"
r=$(LTS_REAL_BWRAP=$T/fake "$W" --ro-bind / / --ro-bind / / true)
ok "only the first root bind gets it" "--ro-bind|/|/|--tmpfs|/srv/lts/api|--ro-bind|/|/|true|" "$r"
r=$(LTS_REAL_BWRAP=$T/fake "$W" --bind /x /x 'a b' 2>/dev/null); rc=$?
ok "no root bind: refused" "125:" "$rc:$r"
r=$(LTS_REAL_BWRAP=$T/fake "$W" --ro-bind / / sh -c 'echo "--ro-bind / /"'); 
ok "arguments with spaces kept" "--ro-bind|/|/|--tmpfs|/srv/lts/api|sh|-c|echo \"--ro-bind / /\"|" "$r"
if [ "${1:-}" = --real ]; then
  sudo install -d -m 700 -o "$(id -u)" /srv/lts/api; echo secret > /srv/lts/api/keys.json
  r=$("$W" --unshare-all --die-with-parent --new-session --ro-bind / / --tmpfs /tmp --dev /dev --proc /proc sh -c 'ls -A /srv/lts/api | wc -l; cat /srv/lts/api/keys.json 2>&1 | head -1')
  ok "real: /srv/lts/api empty inside" "0
cat: /srv/lts/api/keys.json: No such file or directory" "$r"
  mkdir -p "$T/state/store/commands" "$T/empty"
  r=$(bwrap --unshare-all --die-with-parent --ro-bind / / --bind "$T/state" "$T/state" --ro-bind "$T/empty" "$T/state/store/commands" \
      sh -c "mv '$T/state/store/commands' '$T/state/store/x' 2>&1; rmdir '$T/state/store/commands' 2>&1; touch '$T/state/store/commands/f' 2>&1")
  ok "real: ro mount point: rename, rmdir, write all refused" "2 1" "$(echo "$r" | grep -c 'resource busy') $(echo "$r" | grep -c 'Read-only')"
  # leanfastd's view of the work tree (start.sh): nothing (the client sends the bytes over the socket)
  mkdir -p "$T/work/c/h" "$T/work/job1"; echo secret-job > "$T/work/job1/f.lean"; echo staged > "$T/work/c/h/x.lean"
  r=$(bwrap --unshare-all --die-with-parent --ro-bind / / --tmpfs "$T/work" sh -c "ls -A '$T/work' | wc -l")
  ok "real: leanfastd sees an empty work tree" "0" "$(echo $r)"
fi
exit $fail
