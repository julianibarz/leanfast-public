#!/usr/bin/env python3
"""A derived state's index set, made from its base's (`overlay`), gives what stock gives (CLI serve mode).

  python3 tests/test_index_overlay.py

A library of three levels over Init: A, B (imports A), C (imports B), each with lemmas that `exact?`,
`apply?` and `rw?` find: star-keyed ones (conclusion `?p` or `?a = ?b`, the list tried last; only the
library's own close the goals, so the one reported and the order of `apply?`'s list show the list's
order), ones under roots of the base (`LE.le`, `Eq` on `fa`) and under a root of their own. One engine
primes `import A`, then `import B` and `import C`: A's set is derived from Init's (the header of the
waiting file), B's from A's, C's from B's. Then each search file is checked on the prebuilt set and must
equal stock to the byte: the same candidates in the same order (`apply?` and `rw?` list all they find).
"""
import json, os, subprocess, sys, tempfile
HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
from lfharness import Engine, _run_stock, LEAN  # noqa: E402

fails = 0


def ok(cond, what):
    global fails
    print(f"{'ok  ' if cond else 'FAIL'} {what}", flush=True)
    fails += not cond


def level(x, prev):
    imp = f"import {prev}\n" if prev else ""
    first = not prev
    return imp + "\n".join([
        "@[irreducible] def W (p : Prop) : Prop := p" if first else "",
        f"theorem {x}_star (p : Prop) (h : W p) : p := by unfold W at h; exact h",
        f"theorem {x}_star' (p : Prop) (h : W (W p)) : p := by unfold W at h; exact h",
        f"theorem {x}_eq {{α : Type}} (u v : α) (h : W (u = v)) : u = v := by unfold W at h; exact h",
        f"theorem {x}_le (a b : Nat) (h : a < b) : a ≤ b := Nat.le_of_lt h",
        f"theorem {x}_le' (a b : Nat) (h : a + 1 ≤ b) : a ≤ b := Nat.le_of_succ_le h",
        "def fa (n : Nat) : Nat := n + 1" if first else "",
        f"theorem fa_{x} (n : Nat) : fa n = n + 1 := rfl",
        f"theorem fa_{x}' (n : Nat) : fa n = Nat.succ n := rfl",
        f"def g{x} (n : Nat) : Nat := 2 * n",
        f"theorem g{x}_eq (n : Nat) : g{x} n = n + n := by unfold g{x}; omega",
        f"theorem g{x}_fa (n : Nat) : fa (g{x} n) = 2 * n + 1 := rfl",
        ""])


SEARCH = {
    "le": "example (a b : Nat) (h : a < b) : a ≤ b := by exact?\n",
    "le_apply": "example (a b : Nat) (h : a < b) : a ≤ b := by apply?\n",
    "fa_apply": "example (x : Nat) : fa x = x + 1 := by apply?\n",
    "fa_rw": "example (x : Nat) : fa x = x + 1 := by rw?\n",
    "fa_rw_at": "example (x : Nat) (h : fa x = 5) : x + 1 = 5 := by rw? at h\n",
    "star": "example (q : Prop) (h : W q) : q := by exact?\n",
    "star_apply": "example (q : Prop) (h : W q) : q := by apply?\n",
    "eq_star": "example (x y : Nat) (h : W (x = y)) : x = y := by exact?\n",
    "eq_star_apply": "example (x y : Nat) (h : W (x = y)) : x = y := by apply?\n",
    "own": "example (n : Nat) : gA n = n + n := by rw?\n",
}


def main():
    lib = tempfile.mkdtemp(prefix="lfov-lib-")
    prev = None
    for x in "ABC":
        open(os.path.join(lib, f"{x}.lean"), "w").write(level(x, prev))
        subprocess.run([LEAN, "--root=.", "-o", f"{x}.olean", f"{x}.lean"], cwd=lib, check=True,
                       env=dict(os.environ, LEAN_PATH=lib))
        prev = x
    os.environ["LEAN_PATH"] = lib
    work = tempfile.mkdtemp(prefix="lfov-")
    open(os.path.join(work, "_leanfast_indexes.lean"), "w").write("")
    names = []
    for x in "ABC":
        open(os.path.join(work, f"plain{x}.lean"), "w").write(f"import {x}\nexample : True := trivial\n")
        for k, body in SEARCH.items():
            n = f"{k}{x}.lean"
            open(os.path.join(work, n), "w").write(f"import {x}\n" + body.replace("gA", f"g{x}"))
            names.append(n)
    log = os.path.join(work, "ix.log")
    os.environ["LEANFAST_INDEX_LOG"] = log
    eng = Engine(tempfile.mkdtemp(prefix="lfstore-"))
    try:
        for x in "ABC":
            r = eng.check(f"plain{x}.lean", work)
            eng.check("_leanfast_indexes.lean", work)
            print(f"plain{x}: header {(r.get('stats') or {}).get('headerSrc')}", flush=True)
        primes = [j for j in map(json.loads, open(log)) if j.get("event") == "prime" and "ms" in j]
        src = {}
        for j in primes:
            for x in "ABC":
                if f"import {x}]" in j["state"]:
                    src[x] = (j.get("src"), j.get("ms"), j.get("entries"))
        # A's state is derived from Init's (the waiting file's header), so A's set is derived from Init's
        ok(all(src.get(x, ("",))[0] == "derived" for x in "ABC"), f"A, B and C derived: {src}")
        for n in names:
            exp = _run_stock(n, work, lean_path=lib)
            r = eng.check(n, work)
            st = r.get("stats") or {}
            same = r.get("out") == exp["out"] and r.get("code") == exp["code"]
            pre = st.get("indexSrc") == "prebuilt"
            ok(same and pre, f"{n}: same={same} indexSrc={st.get('indexSrc')!r} "
                             f"({exp['out'].count(chr(10))} lines of output)")
            if not same:
                print("  stock :", exp["out"][:1500].replace("\n", "\n          "))
                print("  engine:", (r.get("out") or "")[:1500].replace("\n", "\n          "))
    finally:
        eng.close()
    print("all ok" if not fails else f"{fails} failed")
    sys.exit(1 if fails else 0)


main()
