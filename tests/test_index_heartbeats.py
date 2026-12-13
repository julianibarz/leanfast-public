#!/usr/bin/env python3
"""A check's first use of a prebuilt index costs the heartbeats stock's build of it costs (lean/discrhook.c
`lf_ix_first`, Leanfast/Image.lean "What a first use costs").

  python3 tests/test_index_heartbeats.py        (LF_SERVER, LF_CLIENT: as tests/test_crash.py)
  LF_HB_MATHLIB=1 python3 tests/test_index_heartbeats.py  (also set LEAN_PATH to Mathlib's dependencies)

Stock builds `exact?`'s and `rw?`'s trees and the premise selectors' two maps on a file's first use, on the
using thread; the server installs them ready-made and charges that thread instead. Tactic costs are read on
the thread that runs the tactic (`hbm NAME tac` logs `hbd NAME heartbeats`).

* `import Lean`: what a first use costs beyond a later use of the same search, against stock's (searches
  cost a little differently here for other reasons, the same for every use): `apply?` and `exact?` (two
  examples, the second one the later use), `rw?` (twice in one declaration), `suggestions` (first use
  only). Repeated checks of the same header in the same server give the same costs, including with a
  pause between the examples so their index holds end before the next search.
* A use racing the first use's build (a theorem body is elaborated beside the command after it, which uses
  the tree before stock's build ends and builds it again) is charged too.
* An asynchronous theorem immediately after a synchronous first search inherits the completed build's
  time. Its `exact?`/`apply?` must not pay for that build again.
* Init only: the least `maxHeartbeats` under which `exact?`, `apply?` and `rw?` succeed is stock's, and just
  under it the output is stock's too (the search runs out of heartbeats).
* Optional Mathlib: all four tactic deltas of data/hbprobe-mathlib.lean match stock.
"""
import json, os, re, shutil, sys, tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
sys.path.insert(0, HERE)
import test_crash as tc  # noqa: E402

FIRST_TOL = int(os.environ.get("LF_HB_TOL", "500"))
# `rw?`'s first use leaves cache entries whose keys hold the build's metavariables: a later `rw?` in the
# same declaration finds stock's own, and not those given here
RW_TOL = int(os.environ.get("LF_HB_RW_TOL", "12000"))
RACE_TOL = 5000

HBM = """import Lean
open Lean Elab Tactic in
elab "hbm " n:ident t:tactic : tactic => do
  let h0 ← IO.getNumHeartbeats
  evalTactic t
  logInfo m!"hbd {n.getId} {(← IO.getNumHeartbeats) - h0}"
"""

AFTER_FIRST = HBM + """set_option maxHeartbeats 0 in
example (a b c : Nat) (h : a ≤ b) (h2 : b ≤ c) : a ≤ c := by hbm FIRST apply?
set_option maxHeartbeats 0 in
theorem AFTER (a b : Nat) : a + b = b + a := by hbm later TACTIC
"""

FILES = {
    "uses.lean": HBM + """set_option maxHeartbeats 0 in
example (a b c : Nat) (h : a ≤ b) (h2 : b ≤ c) : True := by
  have h1 : a ≤ c := by hbm x1 apply?
  have h3 : a + 0 = a := by hbm e1 exact?
  trivial
set_option maxHeartbeats 0 in
example (a b c : Nat) (h : a ≤ b) (h2 : b ≤ c) : True := by
  have h1 : a ≤ c := by hbm x2 apply?
  have h3 : a + 0 = a := by hbm e2 exact?
  trivial
set_option maxHeartbeats 0 in
example (a b c : Nat) (h : a ≤ b) (h2 : b ≤ c) : a * 2 + 0 ≤ c * 2 := by
  hbm r1 rw?
  hbm r2 rw?
  omega
set_option maxHeartbeats 0 in
example (l : List Nat) : True := by
  have h6 : l.reverse.reverse = l := by hbm s1 (suggestions; simp)
  trivial
""",
    # the theorem's body runs beside the example after it, which uses the tree while stock still builds it
    "race.lean": HBM + """set_option maxHeartbeats 0 in
theorem foo (a b c : Nat) (h : a ≤ b) (h2 : b ≤ c) : a * 2 + 0 ≤ c * 2 := by
  have h1 : a ≤ c := by hbm g1 apply?
  omega
set_option maxHeartbeats 0 in
example : True := by
  have h1 : ∀ l : List Nat, (l ++ []).length = l.length := by hbm g2 apply?
  trivial
""",
    # the same search as g2, no first use and no race
    "norace.lean": HBM + """set_option maxHeartbeats 0 in
example (a b c : Nat) (h : a ≤ b) (h2 : b ≤ c) : a * 2 + 0 ≤ c * 2 := by
  have h1 : a ≤ c := by hbm n1 apply?
  omega
set_option maxHeartbeats 0 in
example : True := by
  have h1 : ∀ l : List Nat, (l ++ []).length = l.length := by hbm n2 apply?
  trivial
""",
}

BOUNDARY = {
    "exact": "example (a b : Nat) : a + b = b + a := by exact?",
    "apply": "example (a b c : Nat) (h : a ≤ b) (h2 : b ≤ c) : a ≤ c := by apply?",
    "rw": "example (l : List Nat) : (l ++ []).length = l.length := by rw?",
}

failures = []


def check(ok, what):
    print(("ok   " if ok else "FAIL ") + what, flush=True)
    if not ok:
        failures.append(what)


def costs(out):
    return {m.group(1): int(m.group(2)) for m in re.finditer(r"hbd (\w+) (\d+)", out)}


class Run:
    def __init__(self, top, s):
        self.top, self.s, self.n = top, s, 0

    def ours(self, name, text):
        open(os.path.join(self.top, name), "w").write(text)
        out = {}
        tc.client(self.top, name, out)
        code, o, _, _ = out[name]
        return code, o

    def stock(self, name, text):
        open(os.path.join(self.top, name), "w").write(text)
        code, o = tc.stock(self.top, name)
        return code, o.replace(name, "F")


def first_use(run):
    s = costs(run.stock("uses.lean", FILES["uses.lean"])[1])
    o = costs(run.ours("uses.lean", FILES["uses.lean"])[1])
    print("stock:", s, "\nours: ", o, flush=True)
    for first, later, tol in (("x1", "x2", FIRST_TOL), ("e1", "e2", FIRST_TOL), ("r1", "r2", RW_TOL)):
        if not all(k in d for d in (s, o) for k in (first, later)):
            check(False, f"{first}/{later}: costs missing")
            continue
        r = (o[first] - o[later]) - (s[first] - s[later])
        check(abs(r) <= tol, f"{first}: first use beyond the later one {o[first] - o[later]}, stock "
                             f"{s[first] - s[later]}: residual {r:+d} (tolerance {tol})")
    if "s1" in s and "s1" in o:
        r = o["s1"] - s["s1"]
        check(abs(r) <= FIRST_TOL, f"s1: suggestions' first use {o['s1']}, stock {s['s1']}: {r:+d}")
    gap = FILES["uses.lean"].replace("  trivial\nset_option", "  trivial\n#eval IO.sleep 100\nset_option", 1)
    expected = {"x1", "x2", "e1", "e2", "r1", "r2", "s1"}
    check(s.keys() == o.keys() == expected, "first check: all tactic costs present")
    for name, text in (("uses2.lean", FILES["uses.lean"]), ("uses3.lean", FILES["uses.lean"]),
                       ("uses_gap.lean", gap), ("uses_gap2.lean", gap)):
        later = costs(run.ours(name, text)[1])
        if later.keys() != expected:
            check(False, f"{name}: costs missing: {expected - later.keys()}")
            continue
        # the first check also makes the process's first calls of the code it runs (`lean_obj_once`)
        same = {k: later[k] - o[k] for k in expected if k in o}
        check(all(abs(v) <= (RW_TOL if k.startswith("r") else FIRST_TOL) for k, v in same.items()),
              f"{name}: differences from first check {same}")
        residuals = {k: later[k] - s[k] for k in expected if k in s}
        check(all(abs(v) <= (RW_TOL if k.startswith("r") else FIRST_TOL) for k, v in residuals.items()),
              f"{name}: differences from stock {residuals}")


def race(run):
    s = {**costs(run.stock("race.lean", FILES["race.lean"])[1]),
         **costs(run.stock("norace.lean", FILES["norace.lean"])[1])}
    o = {**costs(run.ours("race.lean", FILES["race.lean"])[1]),
         **costs(run.ours("norace.lean", FILES["norace.lean"])[1])}
    print("stock:", s, "\nours: ", o, flush=True)
    if not all(k in d for d in (s, o) for k in ("g2", "n2")):
        check(False, "race: costs missing")
        return
    built = s["g2"] - s["n2"]
    if built < 500000:
        print(f"note: stock's g2 did not race this time ({built:+d}): not checked", flush=True)
        return
    r = (o["g2"] - o["n2"]) - built
    check(abs(r) <= RACE_TOL, f"g2: a use racing the build: {o['g2'] - o['n2']:+d}, stock {built:+d}: {r:+d}")


def after_first(run):
    for tactic in ("exact?", "apply?"):
        suffix = tactic[:-1]
        name = f"after_first_{suffix}.lean"
        first = f"first_{suffix}"
        text = AFTER_FIRST.replace("TACTIC", tactic).replace("FIRST", first).replace("AFTER", f"after_first_{suffix}")
        sc, so = run.stock(name, text)
        oc, oo = run.ours(name, text)
        s, o = costs(so), costs(oo)
        check(sc == oc == 0, f"{name}: both checks succeed (stock {sc}, ours {oc})")
        if s.keys() != o.keys() or s.keys() != {first, "later"}:
            check(False, f"{name}: costs missing (stock {s}, ours {o})")
            continue
        for key in (first, "later"):
            r = o[key] - s[key]
            check(abs(r) <= FIRST_TOL,
                  f"{name} {key}: ours {o[key]}, stock {s[key]}: {r:+d} (tolerance {FIRST_TOL})")


def probe_costs(text, out):
    lines = [i for i, line in enumerate(text.splitlines(), 1) if line.strip() == "hb"]
    readings = re.findall(r"(?m)^.*?:(\d+):\d+: info: hb (\d+)\r?$", out)
    if not readings:
        # `lean FILE` prints messages without positions here: they come in source order
        plain = re.findall(r"(?m)^hb (\d+)\r?$", out)
        if len(lines) == 8 and len(plain) == 8:
            readings = list(zip(map(str, lines), plain))
    by_line = {int(line): int(n) for line, n in readings}
    if len(lines) != 8 or len(readings) != 8 or set(by_line) != set(lines):
        raise ValueError(f"expected eight positioned hb readings, got {readings}")
    return {name: by_line[end] - by_line[start]
            for name, start, end in zip(("first_apply", "second_apply", "t3_exact", "rw"),
                                        lines[::2], lines[1::2])}


def mathlib(run):
    with open(os.path.join(HERE, "data", "hbprobe-mathlib.lean")) as f:
        text = f.read()
    name = "hbprobe-mathlib.lean"
    sc, so = run.stock(name, text)
    check(sc == 0, f"Mathlib probe: stock succeeds (exit {sc})")
    try:
        s = probe_costs(text, so)
    except ValueError as e:
        check(False, f"Mathlib stock: {e}")
        return
    for attempt in range(3):
        # Repeated checks retain the same primed set.
        oc, oo = run.ours(f"hbprobe-mathlib-{attempt}.lean", text)
        check(oc == 0, f"Mathlib probe {attempt}: ours succeeds (exit {oc})")
        try:
            o = probe_costs(text, oo)
        except ValueError as e:
            check(False, f"Mathlib ours {attempt}: {e}")
            continue
        for key in s:
            tol = RW_TOL if key == "rw" else RACE_TOL
            r = o[key] - s[key]
            check(abs(r) <= tol, f"Mathlib {attempt} {key}: ours {o[key]}, stock {s[key]}: "
                                f"{r:+d} (tolerance {tol})")


def prime_bytes(path):
    with open(path) as f:
        primes = [j for j in map(json.loads, f) if j.get("event") == "prime" and "ms" in j]
    check(bool(primes), "prime events present")
    for j in primes:
        n = j.get("bytes")
        check("bytes" in j and (n is None or type(n) is int and n >= 0)
              and j.get("bytesKind") == "process-private-growth",
              f"prime bytes: {n} ({j.get('bytesKind')}); null means memory probe unavailable")


def boundary(run, key, body):
    def text(n):
        return f"set_option maxHeartbeats {n} in\n{body}\n"

    def solved(out):
        return "Try this" in out and "error" not in out

    seq = [0]

    def least(f):
        lo, hi = 1, 64
        while not solved(f(hi)[1]):
            lo, hi = hi, hi * 4
            if hi > 100000:
                return None
        while lo < hi:
            mid = (lo + hi) // 2
            if solved(f(mid)[1]):
                hi = mid
            else:
                lo = mid + 1
        return lo

    def stock(n):
        return run.stock(f"b_{key}_s.lean", text(n))

    def ours(n):
        seq[0] += 1
        return run.ours(f"b_{key}_{seq[0]}.lean", text(n))

    bs, bo = least(stock), least(ours)
    check(bs == bo and bs is not None, f"{key}: least maxHeartbeats stock {bs}, ours {bo}")
    if bs and bs > 1:
        # the same, but for where the limit was found exceeded
        def norm(r):
            return r[0], re.sub(r"timeout at `[^`]*`", "timeout at", r[1].replace(f"b_{key}_{seq[0]}.lean", "F"))
        so, oo = norm(stock(bs - 1)), norm(ours(bs - 1))
        check(so == oo, f"{key}: maxHeartbeats {bs - 1}: stock's output (exit {so[0]}): "
                        f"{'same' if so == oo else repr(oo[1][:300]) + ' against ' + repr(so[1][:300])}")


def main():
    top = tempfile.mkdtemp(prefix="lfhb-")
    log = os.path.join(top, "indexes.jsonl")
    os.environ["LEANFAST_INDEX_LOG"] = log
    s = tc.Servers(top)
    s.start()
    run = Run(top, s)
    try:
        first_use(run)
        race(run)
        after_first(run)
        for key, body in BOUNDARY.items():
            boundary(run, key, body)
        if os.environ.get("LF_HB_MATHLIB") == "1":
            mathlib(run)
        prime_bytes(log)
    finally:
        s.p.terminate()
        s.p.wait(30)
    if failures:
        print(f"{len(failures)} failed; files in {top}")
        sys.exit(1)
    shutil.rmtree(top, ignore_errors=True)
    print("all ok")


if __name__ == "__main__":
    main()
