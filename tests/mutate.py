#!/usr/bin/env python3
"""Mutation test: realistic edit sequences on real files, every version compared with stock `lean`.

For each input file the engine's `outline` gives the commands and the source ranges of proofs and bodies.
From these a sequence of versions is built the way an agent edits a proof file (a proof replaced by `sorry`
and restored, `#print axioms` added, a blank line at the top, a comment changed, a lemma inserted, two
declarations swapped, a definition body changed, a broken proof, a duplicated command). All versions are
checked in order at the same path through one engine process.

usage: mutate.py [-v] [--json OUT] [--keep DIR] [--seed N] FILE.lean...
  --keep DIR   write the version sequence of every failing file to DIR as a difftest scenario
"""
import json, os, random, shutil, subprocess, sys, tempfile
from concurrent.futures import ThreadPoolExecutor
from lfharness import ENGINE, MARK, Engine, run_one, stock_text, first_diff, MAX_RSS_MB


def outline(path):
    p = subprocess.run([ENGINE, "outline", path], capture_output=True, timeout=180, stdin=subprocess.DEVNULL)
    i = p.stdout.rfind(MARK)
    if p.returncode != 0 or i < 0:
        return None
    return json.loads(p.stdout[i + len(MARK):].split(b"\n")[0])


class Doc:
    """A file as header text, command texts and the gaps (blank lines, comments) after each command."""
    def __init__(self, data, ol):
        cmds = [c for c in ol["cmds"] if c["Stop"] > c["Start"]]
        self.cmds = cmds
        self.pre = data[:cmds[0]["Start"]] if cmds else data
        self.texts = [data[c["Start"]:c["Stop"]] for c in cmds]
        self.gaps = [data[c["Stop"]:(cmds[i + 1]["Start"] if i + 1 < len(cmds) else len(data))]
                     for i, c in enumerate(cmds)]
        self.suffix = b""

    def copy(self):
        d = Doc.__new__(Doc)
        d.cmds, d.pre, d.texts, d.gaps, d.suffix = self.cmds, self.pre, list(self.texts), list(self.gaps), self.suffix
        return d

    def render(self):
        return self.pre + b"".join(t + g for t, g in zip(self.texts, self.gaps)) + self.suffix

    def rel(self, i, key):
        return self.cmds[i][key] - self.cmds[i]["Start"]

    def set_val(self, i, new):
        """Replaces the `:= ...` part of declaration i (only valid on an unmodified command text)."""
        t = self.texts[i]
        self.texts[i] = t[:self.rel(i, "valStart")] + new + t[self.rel(i, "valStop"):]

    def set_body(self, i, f):
        t = self.texts[i]
        a, b = self.rel(i, "bodyStart"), self.rel(i, "bodyStop")
        self.texts[i] = t[:a] + f(t[a:b]) + t[b:]

    def after(self, i, text):
        """Inserts a command after command i, before the gap that follows it."""
        self.gaps[i] = b"\n\n" + text + (self.gaps[i] if self.gaps[i].strip(b" \t\r") .startswith(b"\n") else b"\n" + self.gaps[i])


def versions(data, ol, rng):
    """The edit sequence for one file: a list of (name, bytes)."""
    orig = Doc(data, ol)
    n = len(orig.cmds)
    thms = [i for i, c in enumerate(orig.cmds) if c.get("decl") == "theorem" and "valStart" in c]
    defs = [i for i, c in enumerate(orig.cmds) if c.get("decl") in ("def", "abbrev") and "bodyStart" in c]
    noenv = [i for i, c in enumerate(orig.cmds) if c["cls"] == "noEnv"]
    if len(thms) < 2:
        return []
    a = rng.choice(thms[:-1])                      # a theorem with theorems after it
    later = [i for i in thms if i > a]
    b = later[-1]
    c = rng.choice(later)
    name = lambda i: orig.cmds[i]["name"].encode()
    out = [("orig", data), ("again", data)]

    d = orig.copy(); d.set_val(a, b":= sorry")
    out.append(("sorry-A", d.render()))

    d = d.copy()
    d.after(a, b"#print axioms " + name(a))
    d.suffix += b"\n#print axioms " + name(b) + b"\n"
    out.append(("sorry-A+axioms", d.render()))

    d2 = orig.copy()
    d2.after(a, b"#print axioms " + name(a))
    d2.suffix += b"\n#print axioms " + name(b) + b"\n"
    out.append(("restored+axioms", d2.render()))

    d3 = d2.copy(); d3.pre = b"\n" + d3.pre
    out.append(("blank-top", d3.render()))

    g = rng.randrange(max(1, n // 2))
    d4 = d3.copy(); d4.gaps[g] = b"\n\n-- lf: a changed comment\n" + d4.gaps[g]
    out.append(("comment", d4.render()))

    m = rng.randrange(n // 3, max(n // 3 + 1, 2 * n // 3))
    d5 = d4.copy(); d5.after(m, b"theorem lf_inserted (n : Nat) : n + 0 = n := by\n  simp")
    out.append(("insert-lemma", d5.render()))

    decls = [i for i, cm in enumerate(orig.cmds) if "decl" in cm and cm.get("decl") != "example"]
    pairs = [(i, j) for i, j in zip(decls, decls[1:]) if j == i + 1]
    if pairs:
        i, j = rng.choice(pairs)
        d6 = orig.copy(); d6.texts[i], d6.texts[j] = d6.texts[j], d6.texts[i]
        out.append(("swap", d6.render()))
        out.append(("unswap", data))

    d7 = orig.copy()
    if defs:
        k = rng.choice(defs)
        d7.set_body(k, lambda body: b"(" + body + b")")
        out.append(("def-body", d7.render()))
    d8 = d7.copy(); d8.set_val(c, b":= by sorry")
    out.append(("by-sorry-C", d8.render()))
    d8b = d8.copy(); d8b.after(b, b"#print axioms " + name(b))
    out.append(("by-sorry-C+axioms", d8b.render()))

    d9 = orig.copy(); d9.set_val(a, b":= by exact lf_no_such_lemma")
    d9.after(b, b"#print " + name(a))
    out.append(("broken-A+print", d9.render()))

    if defs:
        k = rng.choice(defs)
        d10 = orig.copy(); d10.set_body(k, lambda body: b"sorry")
        out.append(("def-sorry", d10.render()))

    if noenv:
        k = rng.choice(noenv)
        d11 = orig.copy(); d11.after(k, d11.texts[k])
        out.append(("dup-noenv", d11.render()))
        d12 = orig.copy(); d12.texts[k] = b""
        out.append(("del-noenv", d12.render()))

    out.append(("orig-last", data))
    return out


def main():
    args = sys.argv[1:]
    verbose = False
    json_out = keep = None
    seed = 1
    while args and args[0].startswith("-"):
        x = args.pop(0)
        if x in ("-v", "--verbose"): verbose = True
        elif x == "--json": json_out = open(args.pop(0), "a")
        elif x == "--keep": keep = os.path.abspath(args.pop(0))
        elif x == "--seed": seed = int(args.pop(0))
        else: sys.exit("unknown option " + x)
    files = [os.path.abspath(f) for f in args]
    work = tempfile.mkdtemp(prefix="lfmut-")
    store = tempfile.mkdtemp(prefix="lfstore-")
    os.chdir(work)                      # the engine must run where the file is, like stock
    eng = Engine(store)
    counts = {}
    bad_files = 0
    jobs = int(os.environ.get("LF_JOBS", "2"))
    for f in files:
        name = os.path.basename(f)
        data = open(f, "rb").read()
        try:
            ol = outline(f)
        except subprocess.TimeoutExpired:
            ol = None
        vs = versions(data, ol, random.Random(f"{seed}:{name}")) if ol and ol["cmds"] else []
        if not vs:
            print(f"skipped {name}: no outline or fewer than two theorems", flush=True)
            continue
        with ThreadPoolExecutor(jobs) as ex:
            exps = list(ex.map(lambda v: stock_text(name, v[1]), vs))
        if eng.rss_mb() > MAX_RSS_MB:
            eng.restart()
        failed = []
        for (vname, text), exp in zip(vs, exps):
            open(os.path.join(work, name), "wb").write(text)
            rec, exp, got = run_one(eng, name, cwd=work, exp=exp)
            o = rec["outcome"]
            counts[o] = counts.get(o, 0) + 1
            if json_out:
                json_out.write(json.dumps(dict(rec, version=vname)) + "\n"); json_out.flush()
            st = rec.get("stats") or {}
            if verbose or o in ("diff", "died", "timeout"):
                print(f"{o:8}{name}:{vname}: stock {rec['stock_secs']*1000:.0f} ms, fast {rec['fast_secs']*1000:.0f} ms "
                      + " ".join(f"{k}={st.get(k)}" for k in ("cmds", "replayed", "elaborated", "reelab", "stateHits", "axFacts", "strict"))
                      + (" [" + rec["detail"][:200] + "]" if rec.get("detail") else ""), flush=True)
            if o == "diff":
                print(f"--- stock (code {exp['code']}) +++ fast (code {got['code']})")
                print(first_diff(exp["out"], got["out"]), flush=True)
            if o in ("diff", "died", "timeout"):
                failed.append(vname)
        os.remove(os.path.join(work, name))
        if failed:
            bad_files += 1
            if keep:
                os.makedirs(keep, exist_ok=True)
                with open(os.path.join(keep, name[:-5] + ".txt"), "wb") as sc:
                    for vname, text in vs:
                        sc.write(b"=== " + vname.encode() + b"\n" + text + (b"" if text.endswith(b"\n") else b"\n"))
    eng.close()
    shutil.rmtree(work, ignore_errors=True); shutil.rmtree(store, ignore_errors=True)
    total = sum(counts.values())
    print(f"{counts.get('same', 0)}/{total} versions identical to stock; "
          + ", ".join(f"{k} {v}" for k, v in sorted(counts.items())) + f"; files with a failure: {bad_files}")
    sys.exit(1 if bad_files else 0)


main()
