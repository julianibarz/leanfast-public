#!/usr/bin/env python3
"""Where the engine's elaboration time went, from the per-command results in a store directory.

    storeprof.py STORE [--top 40]

Reads every stored command result (JSON; `.facts` files are skipped) and prints the commands with the largest
recorded elaboration time, plus totals by the constructs their text contains. Read-only. Python 3.9 stdlib.
"""
import argparse, json, os, re

CATS = [("decide +kernel", r"decide\s*\+kernel"), ("native_decide", r"\bnative_decide\b"), ("decide", r"\bdecide\b"),
        ("#eval", r"^\s*#eval"), ("norm_num", r"\bnorm_num\b"), ("simp", r"\bsimp(_all|_arith|a)?\b"),
        ("omega", r"\bomega\b"), ("nlinarith/linarith", r"\bn?linarith\b"), ("positivity", r"\bpositivity\b"),
        ("ring/field_simp", r"\b(ring|ring_nf|field_simp)\b"), ("aesop", r"\baesop\b"),
        ("interval_cases/fin_cases", r"\b(interval_cases|fin_cases)\b"), ("grind", r"\bgrind\b"),
        ("exact?/apply?", r"\b(exact|apply|rw)\?"), ("rfl", r"\brfl\b")]


def main():
    ap = argparse.ArgumentParser(); ap.add_argument("store"); ap.add_argument("--top", type=int, default=40)
    a = ap.parse_args()
    rows = []
    for r, _, fs in os.walk(a.store):
        for n in fs:
            if "." in n: continue
            try:
                with open(os.path.join(r, n)) as fh: j = json.load(fh)
            except Exception: continue
            if isinstance(j, dict) and "text" in j: rows.append((int(j.get("elabMs") or 0), j["text"]))
    rows.sort(reverse=True)
    tot = sum(ms for ms, _ in rows)
    print(f"{len(rows)} stored commands, {tot / 1000:.1f} s of recorded elaboration")
    for lim in (10, 100, 1000, 5000):
        sel = [ms for ms, _ in rows if ms >= lim]
        print(f"  commands >= {lim} ms: {len(sel)}, {sum(sel) / 1000:.1f} s")
    cat = {}
    for ms, t in rows:
        hit = [name for name, rx in CATS if re.search(rx, t, re.M)] or ["(none of these)"]
        kind = (re.match(r"\s*(?:@\[[^\]]*\]\s*)*(?:private |protected |noncomputable |unsafe |partial )*(\S+)", t) or [None, "?"])[1]
        for h in hit: cat[h] = cat.get(h, 0) + ms
        cat["kind:" + kind] = cat.get("kind:" + kind, 0) + ms
    print("time by construct present in the command text (a command can count under several):")
    for k, v in sorted(cat.items(), key=lambda kv: -kv[1])[:30]: print(f"  {v / 1000:8.1f} s  {k}")
    print(f"top {a.top} commands:")
    for ms, t in rows[:a.top]:
        print(f"--- {ms} ms, {len(t.splitlines())} lines\n" + "\n".join(t.splitlines()[:12])[:700])


if __name__ == "__main__":
    main()
