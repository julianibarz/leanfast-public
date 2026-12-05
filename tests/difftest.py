#!/usr/bin/env python3
"""Differential test: leanfast engine (serve mode) against stock `lean`.

A scenario is a list of versions of one file, checked in order at the same path, the way an agent
edits and re-checks. Every version's output and exit code must equal stock Lean's.

usage: difftest.py [-v] [--store DIR] SCENARIO.txt...      versions separated by lines "=== name"
       difftest.py [-v] [--json OUT] [--fresh-each] [--at-once N] [--known KNOWN_DIFFS.md] --files FILE.lean...
                                                           each file checked twice; run it in the files' directory
                                                           --at-once N: N files are checked at the same time

--isolated: every check is sent with "isolated": true (`Engine.checkIsolated`); expected statistics other
than the exit code and expected declines do not apply, and every answer must be stock's.

A version name may end in annotations: "file=NAME.lean" puts that version at another path (default: the
scenario's name), "cancel=MS" cancels that check after MS milliseconds (stock is then not run and the output
not compared), "within=MS" is the longest the engine may take, "outcome=decline" expects the engine to
decline, and anything else is checked against the engine's statistics and reply, for example
"=== v2 replayed=3 elaborated=1 code=0". A scenario fails on a difference from stock, an unexpected decline,
a wrong statistic or a missed time limit.

--known: a difference in a file named in backticks in that document counts as "known", not as a failure.
"""
import json, os, re, shutil, sys, tempfile, time
from concurrent.futures import ThreadPoolExecutor
from lfharness import Engine, run_one, run_many, stock, stock_text, first_diff, MAX_RSS_MB


def parse_scenario(fn):
    versions, cur, name = [], None, None
    for line in open(fn, encoding="utf-8"):
        if line.startswith("=== "):
            if cur is not None: versions.append((name, "".join(cur)))
            name, cur = line[4:].strip(), []
        elif cur is not None:
            cur.append(line)
    if cur is not None: versions.append((name, "".join(cur)))
    return versions


def describe(rec):
    st = rec.get("stats") or {}
    s = f"stock {rec['stock_secs']*1000:.0f} ms, fast {rec['fast_secs']*1000:.0f} ms"
    if st:
        s += (f" cmds={st['cmds']} replayed={st['replayed']} elab={st['elaborated']} reelab={st['reelab']} "
              f"states={st['stateHits']} ax={st['axFacts']} strict={st['strict']}")
    if rec.get("detail"):
        s += " [" + rec["detail"][:300] + "]"
    return s


def main():
    args = sys.argv[1:]
    store = None
    files_mode = verbose = fresh_each = isolated = False
    json_out = None
    at_once = 1
    known = set()
    while args and args[0].startswith("-"):
        a = args.pop(0)
        if a == "--store": store = args.pop(0)
        elif a == "--files": files_mode = True
        elif a == "--json": json_out = open(args.pop(0), "a")
        elif a == "--fresh-each": fresh_each = True
        elif a == "--at-once": at_once = int(args.pop(0))
        elif a == "--known": known = set(re.findall(r"`([^`\s]+\.lean)`", open(args.pop(0), encoding="utf-8").read()))
        elif a == "--isolated": isolated = True
        elif a in ("-v", "--verbose"): verbose = True
        else: sys.exit("unknown option " + a)
    own_store = store is None
    if own_store: store = tempfile.mkdtemp(prefix="lfstore-")
    eng = Engine(store)
    counts = {}
    t_stock = t_fast = 0.0
    bad = 0

    def record(label, rec, exp, got):
        nonlocal t_stock, t_fast, bad
        if rec["outcome"] == "diff" and rec["file"] in known:
            rec["outcome"] = "known"
        o = rec["outcome"]
        counts[o] = counts.get(o, 0) + 1
        t_stock += rec["stock_secs"]; t_fast += rec["fast_secs"]
        if json_out:
            json_out.write(json.dumps(dict(rec, label=label)) + "\n"); json_out.flush()
        if verbose or o != "same":
            print(f"{o:8}{label}: {describe(rec)}", flush=True)
        if o == "diff":
            print(f"--- stock (code {exp['code']}) +++ fast (code {got['code']})")
            print(first_diff(exp["out"], got["out"]), flush=True)
        if o in ("diff", "wrong", "died", "timeout", "internal"):
            bad += 1

    if files_mode:
        with ThreadPoolExecutor(int(os.environ.get("LF_JOBS", "2"))) as ex:
            list(ex.map(stock, args))
        for i in range(0, len(args) if at_once > 1 else 0, at_once):
            group = args[i:i + at_once]
            if eng.rss_mb() > MAX_RSS_MB:
                eng.restart()
            for rnd in (1, 2):
                for f, res in zip(group, run_many(eng, group)):
                    record(f"{os.path.basename(f)}#{rnd}", *res)
        for f in args if at_once == 1 else []:
            if fresh_each:
                eng.close()
                shutil.rmtree(store, ignore_errors=True)
                eng = Engine(store)
            elif eng.rss_mb() > MAX_RSS_MB:
                eng.restart()
            for rnd in (1, 2):
                record(f"{os.path.basename(f)}#{rnd}", *run_one(eng, f))
    else:
        work = tempfile.mkdtemp(prefix="lfwork-")
        for fn in args:
            name = os.path.basename(fn).replace(".txt", "") + ".lean"
            for vname, text in parse_scenario(fn):
                want, extra, vfile, within = {}, {}, name, None
                for tok in vname.split()[1:]:
                    k, _, v = tok.partition("=")
                    if k == "cancel": extra["cancelAfterMs"] = int(v)
                    elif k == "file": vfile = v
                    elif k == "within": within = int(v)
                    else: want[k] = v
                data = text.encode("utf-8")
                open(os.path.join(work, vfile), "wb").write(data)
                exp = {"out": "", "code": 130, "secs": 0.0} if extra else stock_text(vfile, data)
                if isolated:
                    want.pop("outcome", None)
                    want = {k: v for k, v in want.items() if k in ("code",)}
                rec, exp, got = run_one(eng, vfile, cwd=work, exp=exp, **extra, **({"isolated": True} if isolated else {}))
                label = f"{os.path.basename(fn)}:{vname}"
                st = rec.get("stats") or {}
                want_outcome = want.pop("outcome", None)
                seen = dict(got or {}, **st)
                wrong = [f"{k}={seen.get(k)} (want {v})" for k, v in want.items()
                         if json.dumps(seen.get(k)) != v and str(seen.get(k)) != v]
                if extra and rec["outcome"] == "diff":
                    rec["outcome"] = "same"
                if within is not None and rec["fast_secs"] * 1000 > within:
                    wrong.append(f"took {rec['fast_secs'] * 1000:.0f} ms (limit {within})")
                if want_outcome is not None:
                    if rec["outcome"] != want_outcome:
                        wrong.append(f"outcome={rec['outcome']} (want {want_outcome})")
                    rec["outcome"] = "same"
                elif rec["outcome"] == "decline":
                    wrong.append("declined: " + rec.get("detail", ""))
                if wrong and rec["outcome"] in ("same", "decline"):
                    rec["outcome"] = "wrong"
                    rec["detail"] = ", ".join(wrong)
                record(label, rec, exp, got)
        shutil.rmtree(work, ignore_errors=True)
    eng.close()
    if own_store: shutil.rmtree(store, ignore_errors=True)
    total = sum(counts.values())
    print(f"{counts.get('same', 0)}/{total} identical to stock; " + ", ".join(f"{k} {v}" for k, v in sorted(counts.items()))
          + f"; stock {t_stock:.1f} s, fast {t_fast:.1f} s")
    sys.exit(1 if bad else 0)


main()
