#!/usr/bin/env python3
"""Memory of the embedded engine, through `lfembed serve` (Linux: RssAnon of the process).

1. Engine::release_memory: after checks that leave states, the states go and the process's anonymous
   memory comes back to about what it was before them; a file checked again gives stock's output.
2. Engine::check_memory: of two checks at once, the one that sits in one allocating command is put far
   above the one that goes through many quick commands.
3. A check stopped by force does not hold on to the states of the others: after a kill, a release still
   gives back what later checks left.
"""
import os, shutil, sys, tempfile, time
from drive import Embed, stock

MB = 1024 * 1024


def proofs(tag, n=150):
    return "".join(
        f"theorem {tag}s{i} (a b c : Nat) (h : a + {i} ≤ b) (h2 : b < c) : a + {i} < c + 1 := by omega\n"
        f"theorem {tag}t{i} (xs ys : List Nat) : (xs ++ ys ++ [{i}]).length = ys.length + xs.length + 1 := by simp; omega\n"
        for i in range(n))


GROW = ("def grow (n : Nat) : Nat := Id.run do\n  let mut acc : Array (List Nat) := #[]\n  for i in [0:n] do\n"
        "    let mut s := 0\n    for j in [0:10] do s := s + j * i\n    acc := acc.push [i, s, s + 1]\n"
        "  return acc.size\n#eval grow 1500000\n")
SPIN = "def spin (n acc : Nat) : Nat :=\n  match n with\n  | 0 => acc\n  | n + 1 => spin n (acc ^^^ n)\n\n#eval spin 4000000000 0\n"

failures = []


def ok(cond, what):
    print(f"{'ok  ' if cond else 'FAIL'} {what}", flush=True)
    if not cond: failures.append(what)


def main():
    top = tempfile.mkdtemp(prefix="lfembedmem-")
    dirs = {}

    def put(name, text):
        d = dirs.setdefault(name, os.path.join(top, name))
        os.makedirs(d, exist_ok=True)
        open(os.path.join(d, "t.lean"), "w").write(text)
        return d

    def same(label, d, r):
        exp = stock("t.lean", d)
        st = r.get("stats") or {}
        ok(not r["fallback"] and r["code"] == exp["code"] and r["out"] == exp["out"],
           f"{label}: same as stock; replayed={st.get('replayed')} reelab={st.get('reelab')} of {st.get('cmds')} commands")

    def anon(e, wait):
        time.sleep(wait)
        return e.stat()["anon_kb"] / 1024

    def release(e):
        e.cmd("release")
        e.expect(lambda r: r.get("release"))
        time.sleep(1.5)
        return e.stat()

    e = Embed(store=os.path.join(top, "store"), cwd="/")
    e.check(1, "t.lean", put("tiny", "theorem tiny : True := trivial\n"))
    # the header's library-search index set is built in the background and kept for good: part of the base
    open(os.path.join(put("indexes", ""), "_leanfast_indexes.lean"), "w").write("")
    e.check(9, "_leanfast_indexes.lean", dirs["indexes"])
    base = release(e)["anon_kb"] / 1024

    texts = {n: proofs(n) for n in "ABC"}
    for i, n in enumerate("AB"):
        same(f"file {n}", put(n, texts[n]), e.check(2 + i, "t.lean", dirs[n]))
    held = anon(e, 0.7)
    st = release(e)
    freed, let_go = st["anon_kb"] / 1024, st["engine"]["states_released_bytes"]
    ok(held - base > 20 and freed - base < 15 and let_go > 20 * MB,
       f"release: {base:.0f} MB before the checks, {held:.0f} MB with their states, {freed:.0f} MB after; "
       f"the engine put the states at {let_go / MB:.0f} MB; its memory figure is {st['engine']['memory_bytes'] / MB:.0f} MB")
    same("file A after the release", dirs["A"], e.check(4, "t.lean", dirs["A"]))

    e.start(10, "t.lean", put("grow", GROW))
    e.start(11, "t.lean", put("A2", proofs("D")))
    time.sleep(2.5)
    figures = []
    for i in (10, 11):
        e.cmd(f"mem {i}")
        figures.append(e.expect(lambda r: r.get("mem") == i)["bytes"])
    big, small = figures
    same("the allocating file", dirs["grow"], e.result(10))
    same("the file of quick commands", dirs["A2"], e.result(11))
    ok(big is not None and big > 30 * MB and (small is None or small < big / 2),
       f"check_memory after 2.5 s: {'-' if big is None else round(big / MB)} MB for the check in one allocating "
       f"command, {'-' if small is None else round(small / MB)} MB for the one with quick commands")
    e.cmd("mem 10")
    ok(e.expect(lambda r: r.get("mem") == 10)["bytes"] is None, "check_memory of a check that has ended: none")

    before = release(e)
    e.cmd("policy park -")
    e.start(20, "t.lean", put("spin", SPIN))
    time.sleep(1.0)
    e.cmd("kill 20")
    r = e.result(20, 60)
    ok(r["killed"], f"an `#eval` loop stopped by force: killed={r['killed']} abandoned={r['abandoned']}")
    same("file C after the kill", put("C", texts["C"]), e.check(21, "t.lean", dirs["C"]))
    held = anon(e, 0.7)
    after = release(e)
    let_go = after["engine"]["states_released_bytes"] - before["engine"]["states_released_bytes"]
    ok(let_go > 10 * MB and held - after["anon_kb"] / 1024 > 10,
       f"release after the kill: the states of the later check ({let_go / MB:.0f} MB by the engine's count) went; "
       f"{held:.0f} MB before, {after['anon_kb'] / 1024:.0f} MB after")
    e.close()
    shutil.rmtree(top, ignore_errors=True)
    print("FAILED: " + "; ".join(failures) if failures else "all ok")
    sys.exit(1 if failures else 0)


main()
