# Parity review: open-math-agents tools/check.sh 403ed63a (2026-12-17)

Verdict: **SAFE** to list 403ed63a in parity_checksh. lts-check's verdicts are unchanged by this diff, and our accepts cannot differ from CI's.

- Reviewed sha256 403ed63a82f8799653835ba52d62d31ebc7f7cd1b57847394ba5581026850fa8 against the last reviewed f0e09b69….
- f0e09b69 = check.sh as of OMA commit ef64575e (2026-12-12). 403ed63a first appears in OMA commit a69fa262 (2026-12-16), as Leanfast 77dc402 says.
- upstream main at 4755027d (2026-12-17T19:32:35Z) still has 403ed63a. Its last check.sh-touching commit is 5d659befdde (17:48Z), which kept the same bytes. Main has not moved past 403ed63a.
- My OMA clone is shallow, so the commits in between were not listed one by one. The diff below is the full file-to-file diff.

## Full diff f0e09b69 -> 403ed63a
```diff
@@ -197,8 +197,9 @@
 NONCE="OMA_AUDIT_$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')"
 # The audit names every declaration from the root namespace, whatever namespace the file ends in.
 ROOT_SKIP=""; for s in $SKIP; do ROOT_SKIP="$ROOT_SKIP _root_.$s"; done
+# Newline, not `:`. A native Windows Python sees `C:/...`, and split(":") opens "C".
 INSERT=""; [ -n "$GUARD" ] && INSERT="$ROOT/tools/oma_guard.lean"
-[ -n "$SKIP" ] && INSERT="$INSERT:$ROOT/tools/oma_audit.lean"
+[ -n "$SKIP" ] && INSERT="$INSERT"$'\n'"$ROOT/tools/oma_audit.lean"
 if [ -n "$INSERT" ]; then
   # tools/oma_guard.lean (and, for a value question, tools/oma_audit.lean) goes right after the imports, so it is elaborated before any declaration of the file; the
   # command that runs it stays at the end. The header is read the way Lean reads it (whitespace, comments, then
@@ -207,7 +208,7 @@
 import re, sys
 src = sys.stdin.buffer.read().decode("utf-8", "surrogateescape")
 # (the `import Lean` of oma_guard.lean is dropped: Lean is imported already, with Mathlib or formal-conjectures)
-audit = "".join(open(f, encoding="utf-8").read() for f in sys.argv[1].split(":") if f)
+audit = "".join(open(f, encoding="utf-8").read() for f in sys.argv[1].split("\n") if f)
 audit = re.sub(r"\Aimport Lean\n", "", audit)
 i, end, n = 0, 0, len(src)
 module = re.compile(r"(?:«[^»]*»|[^\s«/-])+")
```

The only change: the list of files inserted after the imports (oma_guard.lean, and oma_audit.lean for value problems) is now separated by a newline instead of ':'. This is for native Windows Python, where a path is C:/…. What is inserted, where it goes, the scanner and the verdict logic are all unchanged.

## Against lts-check (deploy-kit @605c851, deploy-kit/hetzner/files/srv/lts/bin/lts-check)
Codex, deep, read-only, 181 s:
- lts-check builds its own INSERT list with ':' (lines 645–695), from fixed server paths (/srv/lts/omamain/tools/…) that contain neither ':' nor newlines.
- Empty, guard-only, audit-only and both give the same files in the same order as the new check.sh. The inserted bytes, the "import Lean" removal, the insertion point and the line accounting are identical (check.sh 403ed63a:212–261; lts-check:696–742).
- Codex also extracted the checker code from both scripts and compared 96 cases in memory. Old and new check.sh gave the same bytes and metadata, and lts-check matched after normalizing the nonce. Lean itself was not run.
- Edge cases, both on the CI side and safe under our rule:
  - A CI checkout root containing ':' used to fault and now works. That could only make us fault where CI accepts, which is allowed.
  - A root containing a newline fails earlier in both versions (ROOT is embedded in Python source).
- Submitted file paths never reach INSERT; only trusted tool paths do.
- parity_checksh must hold the full sha256, as it does, not the short id.
