#!/bin/bash
# lts-check header rule (12-19): a shorter replacement must keep main's "-- Credit:" / "-- Source:" lines. Runs the
# shortest-rule block of lts-check itself (extracted) against a throwaway repo, with the real bwrap and main's own
# tools/prooflen.py. Usage: header-rule-test.sh LTS_CHECK MAIN_TOOLS_DIR   (MAIN_TOOLS_DIR holds prooflen.py)
# Needs bash, git, bwrap, python3. No root, no Lean, no network.
set -u
LC=${1:?lts-check}; MT=${2:?dir with main tools/prooflen.py}
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
# the block: from `if [ -n "$ON" ]; then` to its closing top-level `fi`
awk '$0 == "if [ -n \"$ON\" ]; then" {p=1} p {print} p && $0 == "fi" {exit}' "$LC" > "$T/block.sh"
grep -q -- '--check-headers' "$T/block.sh" || { echo "FAIL: block has no header check"; exit 1; }
pass=0 fail=0
chk() { if [[ $1 == "$2" ]]; then pass=$((pass+1)); echo "ok   $3 ($1)"; else fail=$((fail+1)); echo "FAIL $3: got '$1', want '$2'"; fi; }
R=$T/repo; git init -q "$R"; G=(git -C "$R" -c user.email=t@t -c user.name=t)
OMG=$T/om; mkdir -p "$OMG/tools"; cp "$MT/prooflen.py" "$OMG/tools/"
OLDT=$T/omold; mkdir -p "$OLDT/tools"
python3 - "$MT/prooflen.py" "$OLDT/tools/prooflen.py" <<'PY'
import sys; s = open(sys.argv[1]).read()
open(sys.argv[2], "w").write(s.replace("--check-headers", "--no-such-flag"))   # a prooflen.py from before the rule
PY
body_long='theorem t (n : Nat) : n + 0 = n := by
  have h1 : n + 0 = n := by simp
  have h2 : n = n := rfl
  have h3 : n + 0 + 0 = n := by simp
  have h4 : 0 + n = n := by simp
  exact h1'
body_short='theorem t (n : Nat) : n + 0 = n := by simp'
mk_main() { mkdir -p "$R/proofs"; printf '%s\n' "$@" > "$R/proofs/a.lean"; "${G[@]}" add -A >/dev/null; "${G[@]}" commit -qm m; "${G[@]}" rev-parse HEAD; }
# one run of the block in a subshell; prints what it decided
run() {  # $1 = OM dir, $2 = path, then the submission's lines
  local om=$1 p=$2; shift 2
  ( W=$T/w; rm -rf "$W"; mkdir -p "$W"; B=sub.lean; printf '%s\n' "$@" > "$W/$B"
    P=$p OM=$om ENV_COMMIT=$EC KEY=/dev/null HIDEKEY=() OMA_GIT=(git -C "$R") NOW=0 t0=0; declare -A TM
    now_ms() { NOW=0; }; tm() { :; }; limit() { echo 20; }
    reject() { echo "reject:$2"; exit 0; }; fault() { echo "fault:$1"; exit 0; }; tfault() { echo "fault:$1"; exit 0; }
    ON=$(git -C "$R" ls-tree "$EC" -- "$P")
    blk() { source "$T/block.sh"; }   # (in a function, as in lts-check's prechecks(): the block uses `local`)
    SHORTEST_X=''; blk
    echo "pass:${SHORTEST_X:-none}" )
}
hdr='-- Credit: @alice (first proof)'; src='-- Source: https://example.org/a'
EC=$(mk_main "$hdr" "$src" "$body_long")
o=$(run "$OMG" proofs/a.lean "$src" "$body_short"); chk "${o%%:*}" reject "drops the Credit line: rejected"
[[ $o == *"must preserve existing -- Credit: and -- Source: header lines"* ]] && chk ok ok "reject text is main's" || chk "$o" "main's text" "reject text"
o=$(run "$OMG" proofs/a.lean "$hdr" "$body_short"); chk "${o%%:*}" reject "drops the Source line: rejected"
o=$(run "$OMG" proofs/a.lean "$hdr" "$src" "$body_short"); chk "${o%%:*}" pass "keeps both: passes"
[[ $o == *'"replaces_main": true'* ]] && chk ok ok "keeps both: replaces_main true" || chk "$o" replaces_main "replaces_main"
o=$(run "$OMG" proofs/a.lean "-- Credit:   @alice   (first proof)" "$src" "$body_short"); chk "${o%%:*}" pass "header kept with other spacing: passes (main's normalization)"
o=$(run "$OMG" proofs/a.lean "$src" "$hdr" "-- Credit: @bob" "$body_short"); chk "${o%%:*}" pass "both kept, reordered, one added: passes"
o=$(run "$OMG" proofs/new.lean "$body_short"); chk "$o" "pass:none" "new path: unaffected"
o=$(run "$OMG" proofs/a.lean "$hdr" "$src" "$body_long"); chk "${o%%:*}" reject "not shorter: rejected"
[[ $o == *"already proved: proofs/a.lean is on main"* ]] && chk ok ok "not shorter: the length rule's text, unchanged" || chk "$o" "already proved" "not-shorter text"
o=$(run "$OLDT" proofs/a.lean "$hdr" "$src" "$body_short"); chk "${o%%:*}" fault "prooflen.py without --check-headers: fault"
BADT=$T/ombad; mkdir -p "$BADT/tools"
printf '%s\n' 'import sys' '# --check-headers' 'if sys.argv[1:2] == ["--check-headers"]: print("Traceback: boom", file=sys.stderr); sys.exit(1)' 'print("shorter", 10, 1000)' > "$BADT/tools/prooflen.py"
o=$(run "$BADT" proofs/a.lean "$hdr" "$src" "$body_short"); chk "${o%%:*}" fault "exit 1 with other stderr (a crash, not missing headers): fault"
printf '%s\n' 'import sys' '# --check-headers' 'if sys.argv[1:2] == ["--check-headers"]: sys.exit(1)' 'print("shorter", 10, 1000)' > "$BADT/tools/prooflen.py"
o=$(run "$BADT" proofs/a.lean "$hdr" "$src" "$body_short"); chk "${o%%:*}" fault "exit 1 with no stderr: fault"
EC=$(mk_main "$body_long")
o=$(run "$OMG" proofs/a.lean "$body_short"); chk "${o%%:*}" pass "main has no header lines: passes"
echo "pass $pass, fail $fail"; (( fail == 0 ))
