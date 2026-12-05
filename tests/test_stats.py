#!/usr/bin/env python3
"""The timing figures in a check's statistics, through the embedded engine (`lfembed serve`) and the CLI.

  LF_EMBED=embed/target/release/lfembed LF_ENGINE=lean/build/lfengine python3 tests/test_stats.py

1. The header pass that the embedded engine runs before a check is in the check's statistics: the first
   check of a header shows the import (`importMs` > 0, `headerSrc` not "engine", `headerMs` at least
   `importMs`), a second check of it none; `lockWaitMs` is a number.
2. `top`: at most five commands, slowest first, each a non-empty line of at most 80 characters with its time
   and whether it was elaborated, re-elaborated or replayed; the slow command of the file is first, and is
   replayed in the second check.
3. A file of 500 commands: `top` has five entries; the check's time with and without them is printed.
4. The same fields from `lfengine check`.
Every output and exit code must equal stock's.
"""
import json, os, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, os.path.join(HERE, "../embed/exp"))
from drive import Embed, stock, ENGINE, SYSROOT  # noqa: E402

SLOW = "example : ∀ a < 40, ∀ b < 40, (a * b) % 7 = (b * a) % 7 := by decide"
FILE = ("import Lean\n\ndef f (n : Nat) : Nat :=\n  n + 1\n\n"
        "theorem t1 (a b : Nat) :\n    a + b = b + a := by\n  omega\n\n" + SLOW + "\n\n#eval f 3\n")
MANY = "".join(f"def d{i} : Nat := {i}\n" for i in range(500)) + SLOW + "\n"
HOWS = {"elaborated", "reelaborated", "replayed"}
failures = []


def ok(cond, what):
    print(f"{'ok  ' if cond else 'FAIL'} {what}", flush=True)
    if not cond:
        failures.append(what)


def same_as_stock(r, path, cwd, label):
    exp = stock(path, cwd)
    ok(not r.get("fallback") and r["out"] == exp["out"] and r["code"] == exp["code"], f"{label}: output = stock")


def top_ok(st, label, n_max=5):
    top = st.get("top")
    ok(isinstance(top, list) and 0 < len(top) <= n_max, f"{label}: top has 1 to {n_max} entries")
    if not isinstance(top, list):
        return []
    ok(all(0 < len(t["text"]) <= 80 and "\n" not in t["text"] and t["how"] in HOWS and t["ms"] >= 0 for t in top),
       f"{label}: every entry has a one-line text of at most 80 characters, ms and how")
    ok([t["ms"] for t in top] == sorted((t["ms"] for t in top), reverse=True), f"{label}: slowest first")
    return top


def main():
    top_dir = tempfile.mkdtemp(prefix="lfstats-")
    work = os.path.join(top_dir, "w")
    os.makedirs(work)
    open(os.path.join(work, "a.lean"), "w").write(FILE)
    open(os.path.join(work, "many.lean"), "w").write("import Lean\n\n" + MANY)

    e = Embed(os.path.join(top_dir, "store"))
    try:
        r = e.check(1, "a.lean", work)
        st = r["stats"]
        print("first check:", json.dumps(st))
        same_as_stock(r, "a.lean", work, "first check")
        for k in ("headerMs", "importMs", "lockWaitMs", "importWaitMs"):
            ok(isinstance(st.get(k), int) and st[k] >= 0, f"first check: {k} is a number ({st.get(k)})")
        ok(st.get("headerSrc") not in (None, "engine"), f"first check: the header was loaded ({st.get('headerSrc')})")
        ok(st.get("importMs", 0) > 0, "first check: importMs > 0")
        ok(st.get("headerMs", 0) >= st.get("importMs", 0), "first check: headerMs >= importMs")
        ok(st.get("headerMs", 0) <= r["ms"], "first check: headerMs <= the check's wall time")
        ok(st.get("lintersRegistered") == [], "first check: no linters registered")
        top = top_ok(st, "first check")
        ok(bool(top) and top[0]["text"] == SLOW and top[0]["how"] == "elaborated", "first check: the slow command first")
        ok(any(t["text"] == "theorem t1 (a b : Nat) : a + b = b + a := by omega" for t in top),
           "first check: a command over several lines is shown on one line")

        r = e.check(2, "a.lean", work)
        st = r["stats"]
        print("second check:", json.dumps(st))
        same_as_stock(r, "a.lean", work, "second check")
        ok(st.get("headerSrc") == "engine" and st.get("importMs") == 0, "second check: header from the engine's memory")
        top = top_ok(st, "second check")
        ok(any(t["text"] == SLOW and t["how"] == "replayed" for t in top), "second check: the slow command replayed")

        r = e.check(3, "many.lean", work)
        st = r["stats"]
        same_as_stock(r, "many.lean", work, "500 commands")
        top = top_ok(st, "500 commands")
        ok(len(top) == 5 and top[0]["text"] == SLOW, "500 commands: five entries, the slow one first")
        print(f"500 commands: totalMs {st.get('totalMs')}, top {json.dumps(top)}")
    finally:
        e.close()

    # the CLI: no separate header pass, the same fields
    env = dict(os.environ, LEANFAST_SYSROOT=SYSROOT)
    p = subprocess.run([os.path.abspath(ENGINE), "check", os.path.join(top_dir, "cli-store"), "a.lean"], cwd=work,
                       capture_output=True, env=env)
    st = json.loads(p.stderr.decode().strip().splitlines()[-1])
    exp = stock("a.lean", work)
    ok(p.stdout.decode() == exp["out"] and p.returncode == exp["code"], "CLI: output = stock")
    ok(st.get("headerMs", 0) >= st.get("importMs", 0) > 0 and st.get("lockWaitMs") == 0, "CLI: headerMs, importMs")
    top_ok(st, "CLI")

    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


main()
